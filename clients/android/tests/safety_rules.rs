use std::sync::{Arc, Mutex};

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{fingerprint, CachedTree, Device, Shared, Thumb, UiNode};
use freefall_android::safety::{self, Action};
use freefall_client_core::privacy::TargetBinding;

type Calls = Arc<Mutex<Vec<Vec<String>>>>;
type Runner = Box<dyn Fn(&[String]) -> Result<Vec<u8>, String> + Send + Sync>;

struct Fake {
    calls: Calls,
    f: Runner,
}

impl AdbRunner for Fake {
    fn run(&self, args: &[String], _timeout: std::time::Duration) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        (self.f)(args)
    }
}

fn fake_adb(
    serial: &str,
    f: impl Fn(&[String]) -> Result<Vec<u8>, String> + Send + Sync + 'static,
) -> (Adb, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(Fake { calls: calls.clone(), f: Box::new(f) });
    (Adb::with_runner(serial, runner), calls)
}

fn shell_cmd(args: &[String]) -> Option<&str> {
    if args.get(2).map(String::as_str) == Some("shell") {
        args.get(3).map(String::as_str)
    } else {
        None
    }
}

fn exec_out_cmd(args: &[String]) -> Option<&str> {
    if args.get(2).map(String::as_str) == Some("exec-out") {
        args.get(3).map(String::as_str)
    } else {
        None
    }
}

fn make_device(serial: &str, policy: Policy, adb: Adb) -> Device {
    let cfg = DeviceConfig { serial: serial.into(), policy, ..DeviceConfig::default() };
    Device {
        name: "test".into(),
        cfg,
        adb,
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared { size: (640, 800), ..Shared::default() }),
        boot_id: "boot".into(),
    }
}

fn unlocked_focus(focus: &str) -> String {
    format!("  mCurrentFocus=Window{{a1 u0 {focus}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n")
}

fn png_gray(w: u32, h: u32, gray: u8) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&vec![gray; (w * h) as usize]).unwrap();
    }
    out
}

fn uniform_thumb(w: u32, h: u32, gray: u8) -> Thumb {
    Thumb { w: w / 8, h: h / 8, px: vec![gray; ((w / 8) * (h / 8)) as usize] }
}

fn seeded_device(
    serial: &str,
    policy: Policy,
    focus: &str,
    gray: u8,
    extra: impl Fn(&[String]) -> Option<Result<Vec<u8>, String>> + Send + Sync + 'static,
) -> (Device, Calls) {
    let png = Arc::new(png_gray(640, 800, gray));
    let focus_out = Arc::new(unlocked_focus(focus));
    let (adb, calls) = fake_adb(serial, move |args| {
        if let Some(cmd) = shell_cmd(args) {
            if cmd == "dumpsys window" {
                return Ok(focus_out.as_bytes().to_vec());
            }
            if cmd == "dumpsys media_session" {
                return Ok(b"state=PlaybackState {state=0}".to_vec());
            }
            if cmd.starts_with("cmd package resolve-activity") {
                return Ok(b"com.android.launcher3/.Launcher\n".to_vec());
            }
        }
        if exec_out_cmd(args) == Some("screencap | gzip -1") {
            return Ok((*png).clone());
        }
        if let Some(r) = extra(args) {
            return r;
        }
        Ok(Vec::new())
    });
    let dev = make_device(serial, policy, adb);
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.focus = Some(focus.to_string());
        sh.last_thumb = Some(uniform_thumb(640, 800, gray));
        sh.size = (640, 800);
    }
    (dev, calls)
}

#[test]
fn observe_refuses_every_action_with_the_exact_error() {
    let (adb, calls) = fake_adb("s-observe", |_| Ok(Vec::new()));
    let dev = make_device("s-observe", Policy::Observe, adb);
    let err = "policy_refused: observe-only device".to_string();
    assert_eq!(safety::check(&dev, &Action::Tap { x: 1, y: 2, node: None }), Err(err.clone()));
    assert_eq!(safety::check(&dev, &Action::Swipe { from: (1, 2), to: (3, 4) }), Err(err.clone()));
    assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Err(err.clone()));
    assert_eq!(safety::check(&dev, &Action::Text { len: 1 }), Err(err.clone()));
    assert_eq!(safety::check(&dev, &Action::Open { package: "com.android.settings" }), Err(err));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn nav_only_allows_home_and_back_only_on_home_without_media() {
    let serial = "s-nav";
    let media_playing = Arc::new(Mutex::new(false));
    let front = Arc::new(Mutex::new("com.android.launcher3/.Launcher".to_string()));
    let mp = media_playing.clone();
    let fr = front.clone();
    let (adb, _calls) = fake_adb(serial, move |args| {
        if let Some(cmd) = shell_cmd(args) {
            if cmd == "dumpsys window" {
                return Ok(unlocked_focus(&fr.lock().unwrap()).into_bytes());
            }
            if cmd.starts_with("cmd package resolve-activity") {
                return Ok(b"com.android.launcher3/.Launcher\n".to_vec());
            }
            if cmd == "dumpsys media_session" {
                let s = if *mp.lock().unwrap() {
                    "state=PlaybackState {state=3}"
                } else {
                    "state=PlaybackState {state=2}"
                };
                return Ok(s.as_bytes().to_vec());
            }
        }
        Ok(Vec::new())
    });
    let dev = make_device(serial, Policy::NavOnly, adb);
    safety::clear_home_cache(serial);
    assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Ok(()));
    assert_eq!(safety::check(&dev, &Action::Key { code: 4 }), Ok(()));
    assert!(safety::check(&dev, &Action::Key { code: 29 }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Tap { x: 1, y: 1, node: None }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Swipe { from: (0, 0), to: (1, 1) }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Text { len: 1 }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Open { package: "com.android.settings" }).unwrap_err().starts_with("policy_refused:"));

    *front.lock().unwrap() = "com.android.settings/.Settings".into();
    assert!(safety::check(&dev, &Action::Key { code: 3 }).unwrap_err().starts_with("policy_refused:"));
    *front.lock().unwrap() = "com.android.launcher3/.Launcher".into();
    *media_playing.lock().unwrap() = true;
    assert!(safety::check(&dev, &Action::Key { code: 3 }).unwrap_err().starts_with("policy_refused:"));
}

#[test]
fn harmless_allows_only_open_allow_and_home_back_then_keyguard_blocks_open() {
    let serial = "s-harmless";
    let locked = Arc::new(Mutex::new(false));
    let lk = locked.clone();
    let (adb, _calls) = fake_adb(serial, move |args| {
        if let Some(cmd) = shell_cmd(args)
            && cmd == "dumpsys window"
        {
            if *lk.lock().unwrap() {
                return Ok(b"mShowingLockscreen=true\n".to_vec());
            }
            return Ok(unlocked_focus("com.android.settings/.Settings").into_bytes());
        }
        Ok(Vec::new())
    });
    let mut dev = make_device(serial, Policy::Harmless, adb);
    dev.cfg.open_allow = vec!["com.android.settings".into()];
    assert_eq!(safety::check(&dev, &Action::Open { package: "com.android.settings" }), Ok(()));
    assert!(safety::check(&dev, &Action::Open { package: "com.android.calculator2" }).unwrap_err().starts_with("policy_refused:"));
    assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Ok(()));
    assert_eq!(safety::check(&dev, &Action::Key { code: 4 }), Ok(()));
    assert!(safety::check(&dev, &Action::Key { code: 29 }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Tap { x: 1, y: 1, node: None }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Swipe { from: (0, 0), to: (1, 1) }).unwrap_err().starts_with("policy_refused:"));
    assert!(safety::check(&dev, &Action::Text { len: 1 }).unwrap_err().starts_with("policy_refused:"));

    *locked.lock().unwrap() = true;
    assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Ok(()));
    assert_eq!(safety::check(&dev, &Action::Open { package: "com.android.settings" }), Err("keyguard_refused".into()));
}

#[test]
fn keyguard_fixtures_for_android_10_11_and_14_refuse_actions_except_home_back() {
    let fixtures = [
        ("s-kg10", "mShowingLockscreen=true\nmDreamingLockscreen=false\n"),
        ("s-kg11", "isKeyguardShowing=true\nmShowingLockscreen=false\n"),
        ("s-kg14", "mKeyguardShowing=true\nmShowingLockscreen=false\n"),
    ];
    for (serial, fixture) in fixtures {
        let fx = fixture.to_string();
        let (adb, _calls) = fake_adb(serial, move |args| {
            if shell_cmd(args) == Some("dumpsys window") {
                return Ok(fx.as_bytes().to_vec());
            }
            Ok(Vec::new())
        });
        let dev = make_device(serial, Policy::Playground, adb);
        assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Ok(()), "{serial}");
        assert_eq!(safety::check(&dev, &Action::Key { code: 4 }), Ok(()), "{serial}");
        assert_eq!(safety::check(&dev, &Action::Key { code: 29 }), Err("keyguard_refused".into()), "{serial}");
        assert_eq!(
            safety::check(&dev, &Action::Open { package: "com.android.settings" }),
            Err("keyguard_refused".into()),
            "{serial}"
        );
        assert_eq!(
            safety::check(&dev, &Action::Tap { x: 10, y: 10, node: None }),
            Err("keyguard_refused".into()),
            "{serial}"
        );
    }
}

#[test]
fn open_deny_list_refuses_under_every_policy_and_honours_extras() {
    let serial = "s-deny";
    let (adb, _calls) = fake_adb(serial, |args| {
        if shell_cmd(args) == Some("dumpsys window") {
            return Ok(unlocked_focus("com.android.launcher3/.Launcher").into_bytes());
        }
        Ok(Vec::new())
    });
    let mut dev = make_device(serial, Policy::Playground, adb);
    dev.cfg.extra_compose_packages = vec!["com.example.chat".into()];
    let mut packages: Vec<&str> = safety::DEFAULT_OPEN_DENY.to_vec();
    packages.push("com.example.chat");
    for pkg in packages {
        assert_eq!(
            safety::check(&dev, &Action::Open { package: pkg }),
            Err(format!("deny_package: {pkg}")),
            "{pkg}"
        );
        // Harmless with the package in open_allow still refuses at rule 4.
        dev.cfg.policy = Policy::Harmless;
        dev.cfg.open_allow = vec![pkg.to_string()];
        assert_eq!(
            safety::check(&dev, &Action::Open { package: pkg }),
            Err(format!("deny_package: {pkg}")),
            "{pkg}"
        );
        dev.cfg.policy = Policy::Playground;
    }
}

#[test]
fn compose_guard_blocks_bottom_300px_in_compose_apps() {
    let (mut dev, _calls) = seeded_device("s-compose", Policy::Playground, "com.whatsapp/.Chat", 100, |_| None);
    dev.cfg.extra_compose_packages = vec!["com.example.chat".into()];
    let err = safety::check(&dev, &Action::Tap { x: 100, y: 500, node: None }).unwrap_err();
    assert_eq!(err, "compose_guard: tap in the send area of com.whatsapp");
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 100, y: 499, node: None }),
        Ok(()),
        "above the guard passes"
    );
    let err = safety::check(&dev, &Action::Swipe { from: (10, 700), to: (10, 100) }).unwrap_err();
    assert_eq!(err, "compose_guard: tap in the send area of com.whatsapp");
    assert_eq!(safety::check(&dev, &Action::Swipe { from: (10, 100), to: (10, 200) }), Ok(()));

    dev.cfg.policy = Policy::Playground;
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.focus = Some("com.android.settings/.Settings".into());
    }
    // Re-seed focus response for settings: a new device with settings front.
    let (mut settings, _calls2) =
        seeded_device("s-compose-settings", Policy::Playground, "com.android.settings/.Settings", 100, |_| None);
    settings.cfg.extra_compose_packages = vec!["com.example.chat".into()];
    assert_eq!(safety::check(&settings, &Action::Tap { x: 100, y: 700, node: None }), Ok(()));

    for pkg in ["com.google.android.gm", "com.instagram.android", "com.discord", "com.facebook.orca", "com.example.chat"] {
        let serial = format!("s-compose-{pkg}");
        let (mut d, _c) = seeded_device(&serial, Policy::Playground, &format!("{pkg}/.Main"), 100, |_| None);
        d.cfg.extra_compose_packages = vec!["com.example.chat".into()];
        let e = safety::check(&d, &Action::Tap { x: 50, y: 700, node: None }).unwrap_err();
        assert_eq!(e, format!("compose_guard: tap in the send area of {pkg}"));
    }
}

#[test]
fn deny_labels_cover_nodes_turkish_descriptions_extras_and_settings_toggles() {
    let serial = "s-labels";
    let (mut dev, _calls) = seeded_device(serial, Policy::Playground, "com.example/.Main", 100, |_| None);
    let node = |text: &str, desc: &str| UiNode {
        text: text.into(),
        desc: desc.into(),
        package: "com.example".into(),
        ..UiNode::default()
    };
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&node("Send", "")) }),
        Err("deny_label: \"Send\"".into())
    );
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&node("Gönder", "")) }),
        Err("deny_label: \"Gönder\"".into())
    );
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&node("", "Abone Ol")) }),
        Err("deny_label: \"Abone Ol\"".into())
    );
    dev.cfg.extra_deny_labels = vec!["Archive".into()];
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&node("Archive now", "")) }),
        Err("deny_label: \"Archive now\"".into())
    );
    let ordinary = node("Open", "");
    assert_eq!(safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&ordinary) }), Ok(()));

    let toggle = UiNode {
        text: "Wi-Fi".into(),
        package: "com.android.settings".into(),
        checkable: true,
        clickable: true,
        ..UiNode::default()
    };
    let err = safety::check(&dev, &Action::Tap { x: 1, y: 1, node: Some(&toggle) }).unwrap_err();
    assert!(err.contains("com.android.settings"), "{err}");

    // Deny from the cached tree: the clickable ancestor of the tapped text.
    let thumb = uniform_thumb(640, 800, 100);
    let focus = "com.example/.Main";
    let fp = fingerprint(focus, &thumb);
    let ancestor = UiNode {
        package: "com.example".into(),
        bounds: [0, 0, 600, 600],
        clickable: true,
        children: vec![UiNode {
            text: "x".into(),
            package: "com.example".into(),
            bounds: [10, 10, 200, 200],
            ..UiNode::default()
        }],
        text: "Delete".into(),
        ..UiNode::default()
    };
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.last_thumb = Some(thumb);
        sh.focus = Some(focus.into());
        sh.tree = Some(CachedTree { fingerprint: fp, focus: focus.into(), at: std::time::Instant::now(), roots: vec![ancestor] });
    }
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 50, y: 50, node: None }),
        Err("deny_label: \"Delete\"".into())
    );
    // A stale fingerprint ignores the tree.
    {
        let mut sh = dev.shared.lock().unwrap();
        if let Some(t) = sh.tree.as_mut() {
            t.fingerprint ^= 1;
        }
    }
    assert_eq!(safety::check(&dev, &Action::Tap { x: 50, y: 50, node: None }), Ok(()));
}

#[test]
fn fresh_capture_checks_focus_and_thumbnail_and_updates_shared_on_refusal() {
    let serial = "s-fresh";
    let focus_box = Arc::new(Mutex::new("com.example/.Main".to_string()));
    let gray_box = Arc::new(Mutex::new(100u8));
    let fb = focus_box.clone();
    let gb = gray_box.clone();
    let pngs = Arc::new(Mutex::new((png_gray(640, 800, 100), png_gray(640, 800, 200))));
    let pg = pngs.clone();
    let (adb, _calls) = fake_adb(serial, move |args| {
        if shell_cmd(args) == Some("dumpsys window") {
            return Ok(unlocked_focus(&fb.lock().unwrap()).into_bytes());
        }
        if exec_out_cmd(args) == Some("screencap | gzip -1") {
            let g = *gb.lock().unwrap();
            let p = pg.lock().unwrap();
            return Ok(if g == 100 { p.0.clone() } else { p.1.clone() });
        }
        Ok(Vec::new())
    });
    let dev = make_device(serial, Policy::Playground, adb);
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.size = (640, 800);
        sh.focus = Some("com.example/.Main".into());
        sh.last_thumb = Some(uniform_thumb(640, 800, 100));
    }
    assert_eq!(safety::check(&dev, &Action::Tap { x: 100, y: 100, node: None }), Ok(()));
    assert_eq!(safety::check(&dev, &Action::Swipe { from: (10, 10), to: (100, 100) }), Ok(()));

    // Screen changed under the tap: refuse and update Shared with the fresh capture.
    *gray_box.lock().unwrap() = 200;
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 100, y: 100, node: None }),
        Err(safety::STALE_TAP.into())
    );
    {
        let sh = dev.shared.lock().unwrap();
        assert_eq!(sh.last_thumb.as_ref().unwrap().px[0], 200);
        assert_eq!(sh.focus.as_deref(), Some("com.example/.Main"));
    }
    // The refusal refreshed Shared from the fresh capture, so the same tap now
    // matches the current screen.
    assert_eq!(safety::check(&dev, &Action::Tap { x: 100, y: 100, node: None }), Ok(()));
    // Make the thumb stale again to exercise the swipe window check.
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.last_thumb = Some(uniform_thumb(640, 800, 100));
    }
    assert_eq!(
        safety::check(&dev, &Action::Swipe { from: (10, 10), to: (100, 100) }),
        Err(safety::STALE_SWIPE.into())
    );

    // Front app changed: refuse with the focus error and update Shared.
    *gray_box.lock().unwrap() = 100;
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.last_thumb = Some(uniform_thumb(640, 800, 100));
    }
    *focus_box.lock().unwrap() = "com.other/.Activity".into();
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 100, y: 100, node: None }),
        Err(safety::STALE_FOCUS.into())
    );
    {
        let sh = dev.shared.lock().unwrap();
        assert_eq!(sh.focus.as_deref(), Some("com.other/.Activity"));
        assert!(sh.last_thumb.is_some());
    }

    // No frame thumbnail fails closed.
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.last_thumb = None;
        sh.focus = Some("com.other/.Activity".into());
    }
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 100, y: 100, node: None }),
        Err("stale_target: no frame thumbnail".into())
    );
}

#[test]
fn keyguard_accepts_real_oppo_android_10_state_and_true_tokens() {
    let unlocked_oppo = "WINDOW MANAGER POLICY STATE\n    KeyguardServiceDelegate\n      showing=false\n      showingAndNotOccluded=true\n      KeyguardStateMonitor\n        mIsShowing=false\n    mShowingDream=false mDreamingLockscreen=false\n    mStatusBar=Window{db642c7 u0 StatusBar} isStatusBarKeyguard=false\n";
    let locked_fixtures = [
        "    KeyguardServiceDelegate\n      showing=true\n      showingAndNotOccluded=true\n",
        "    KeyguardServiceDelegate\n      showing=false\n      KeyguardStateMonitor\n        mIsShowing=true\n",
        "    mStatusBar=Window{db642c7 u0 StatusBar} isStatusBarKeyguard=true\n",
    ];
    let (adb, _calls) = fake_adb("s-oppo-unlocked", |args| {
        if shell_cmd(args) == Some("dumpsys window") {
            return Ok(unlocked_oppo.as_bytes().to_vec());
        }
        Ok(Vec::new())
    });
    let dev = make_device("s-oppo-unlocked", Policy::Playground, adb);
    assert_eq!(
        safety::check(&dev, &Action::Open { package: "com.android.settings" }),
        Ok(())
    );
    for (i, fixture) in locked_fixtures.iter().enumerate() {
        let serial = format!("s-oppo-locked-{i}");
        let fx = fixture.to_string();
        let (adb, _calls) = fake_adb(&serial, move |args| {
            if shell_cmd(args) == Some("dumpsys window") {
                return Ok(fx.as_bytes().to_vec());
            }
            Ok(Vec::new())
        });
        let dev = make_device(&serial, Policy::Playground, adb);
        assert_eq!(
            safety::check(&dev, &Action::Open { package: "com.android.settings" }),
            Err("keyguard_refused".into()),
            "{fixture}"
        );
        assert_eq!(safety::check(&dev, &Action::Key { code: 3 }), Ok(()), "{fixture}");
        assert_eq!(safety::check(&dev, &Action::Key { code: 29 }), Err("keyguard_refused".into()), "{fixture}");
    }
}

#[test]
fn element_press_checks_clickable_ancestor_label_and_settings_toggle() {
    let (dev, _calls) = seeded_device("s-node-ancestor", Policy::Playground, "com.example/.Main", 100, |_| None);
    let child = UiNode {
        class: "ImageView".into(),
        package: "com.example".into(),
        bounds: [20, 20, 80, 80],
        ..UiNode::default()
    };
    let parent = UiNode {
        desc: "Send".into(),
        package: "com.example".into(),
        bounds: [0, 0, 600, 600],
        clickable: true,
        children: vec![child.clone()],
        ..UiNode::default()
    };
    let thumb = uniform_thumb(640, 800, 100);
    let focus = "com.example/.Main";
    let fp = fingerprint(focus, &thumb);
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.last_thumb = Some(thumb.clone());
        sh.focus = Some(focus.into());
        sh.tree = Some(CachedTree {
            fingerprint: fp,
            focus: focus.into(),
            at: std::time::Instant::now(),
            roots: vec![parent],
        });
    }
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 50, y: 50, node: Some(&child) }),
        Err("deny_label: \"Send\"".into())
    );

    let settings_parent = UiNode {
        package: "com.android.settings".into(),
        bounds: [0, 0, 600, 600],
        clickable: true,
        checkable: true,
        children: vec![child.clone()],
        ..UiNode::default()
    };
    {
        let mut sh = dev.shared.lock().unwrap();
        sh.tree = Some(CachedTree {
            fingerprint: fp,
            focus: focus.into(),
            at: std::time::Instant::now(),
            roots: vec![settings_parent],
        });
    }
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 50, y: 50, node: Some(&child) }),
        Err("deny_toggle: checkable control in com.android.settings".into())
    );
}

#[test]
fn navigation_policy_and_toggle_refusals_use_the_documented_messages() {
    let serial = "s-msg-nav";
    let media = Arc::new(Mutex::new(false));
    let media2 = media.clone();
    let front = Arc::new(Mutex::new("com.android.launcher3/.Launcher".to_string()));
    let front2 = front.clone();
    let (adb, _calls) = fake_adb(serial, move |args| {
        if let Some(cmd) = shell_cmd(args) {
            if cmd == "dumpsys window" {
                return Ok(unlocked_focus(&front2.lock().unwrap()).into_bytes());
            }
            if cmd.starts_with("cmd package resolve-activity") {
                return Ok(b"com.android.launcher3/.Launcher\n".to_vec());
            }
            if cmd == "dumpsys media_session" {
                let s = if *media2.lock().unwrap() {
                    "state=PlaybackState {state=3}"
                } else {
                    "state=PlaybackState {state=2}"
                };
                return Ok(s.as_bytes().to_vec());
            }
        }
        Ok(Vec::new())
    });
    let dev = make_device(serial, Policy::NavOnly, adb);
    safety::clear_home_cache(serial);
    assert_eq!(
        safety::check(&dev, &Action::Key { code: 29 }),
        Err("policy_refused: nav-only allows only HOME and BACK".into())
    );
    assert_eq!(
        safety::check(&dev, &Action::Tap { x: 1, y: 1, node: None }),
        Err("policy_refused: nav-only allows only HOME and BACK".into())
    );
    *front.lock().unwrap() = "com.android.settings/.Settings".into();
    assert_eq!(
        safety::check(&dev, &Action::Key { code: 3 }),
        Err("policy_refused: nav-only allows HOME/BACK only on the home screen".into())
    );
    *front.lock().unwrap() = "com.android.launcher3/.Launcher".into();
    *media.lock().unwrap() = true;
    assert_eq!(
        safety::check(&dev, &Action::Key { code: 4 }),
        Err("policy_refused: nav-only refuses while media is playing".into())
    );

    let (adb2, _calls2) = fake_adb("s-msg-harmless", |args| {
        if shell_cmd(args) == Some("dumpsys window") {
            return Ok(unlocked_focus("com.android.settings/.Settings").into_bytes());
        }
        Ok(Vec::new())
    });
    let harmless = make_device("s-msg-harmless", Policy::Harmless, adb2);
    assert_eq!(
        safety::check(&harmless, &Action::Key { code: 29 }),
        Err("policy_refused: harmless allows only HOME and BACK keys".into())
    );
    assert_eq!(
        safety::check(&harmless, &Action::Swipe { from: (1, 2), to: (3, 4) }),
        Err("policy_refused: harmless allows no taps or swipes".into())
    );
    assert_eq!(
        safety::check(&harmless, &Action::Text { len: 3 }),
        Err("policy_refused: harmless allows no text".into())
    );
    assert_eq!(
        safety::check(&harmless, &Action::Open { package: "com.android.settings" }),
        Err("policy_refused: package not in open_allow".into())
    );

    let node = UiNode {
        text: "Send".into(),
        package: "com.example".into(),
        ..UiNode::default()
    };
    assert_eq!(
        safety::check(&harmless, &Action::Tap { x: 1, y: 1, node: Some(&node) }).unwrap_err(),
        "policy_refused: harmless allows no taps or swipes"
    );
    assert_eq!(
        safety::STALE_SWIPE,
        "stale_target: screen changed under the tap point since the frame"
    );
}
