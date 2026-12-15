use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::{DeviceConfig, Policy};
use freefall_android::device::{Device, Shared, Thumb};
use freefall_android::input::AndroidInput;
use freefall_android::scrcpy;
use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

type Calls = Arc<Mutex<Vec<Vec<String>>>>;
type Runner = Box<dyn Fn(&[String]) -> Result<Vec<u8>, String> + Send + Sync>;

struct Fake {
    calls: Calls,
    f: Runner,
}

impl AdbRunner for Fake {
    fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        (self.f)(args)
    }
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

fn unlocked_focus(focus: &str) -> String {
    format!("  mCurrentFocus=Window{{a1 u0 {focus}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n")
}

fn make_device(serial: &str, policy: Policy) -> (Arc<Device>, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let png = Arc::new(png_gray(640, 800, 100));
    let focus = Arc::new(unlocked_focus("com.example/.Main"));
    let runner = Arc::new(Fake {
        calls: calls.clone(),
        f: Box::new(move |args: &[String]| {
            if let Some(cmd) = shell_cmd(args) {
                if cmd == "dumpsys window" {
                    return Ok(focus.as_bytes().to_vec());
                }
                return Ok(Vec::new());
            }
            if exec_out_cmd(args) == Some("screencap -p") {
                return Ok((*png).clone());
            }
            Ok(Vec::new())
        }),
    });
    let cfg = DeviceConfig {
        serial: serial.into(),
        policy,
        scrcpy_server: "/usr/share/scrcpy/scrcpy-server".into(),
        scrcpy_version: "5.1".into(),
        ..DeviceConfig::default()
    };
    let dev = Arc::new(Device {
        name: "test".into(),
        cfg,
        adb: Adb::with_runner(serial, runner),
        binding: TargetBinding { pid: 1, start_time: 1 },
        shared: Mutex::new(Shared {
            size: (640, 800),
            last_thumb: Some(Thumb { w: 80, h: 100, px: vec![100; 8000] }),
            frame_map: None,
            focus: Some("com.example/.Main".into()),
            tree: None,
            offline_since: None,
        }),
        boot_id: "boot".into(),
    });
    (dev, calls)
}

fn shell_calls(calls: &Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|a| shell_cmd(a).map(str::to_string))
        .collect()
}

fn input_calls(calls: &Calls) -> Vec<String> {
    shell_calls(calls).into_iter().filter(|c| c.starts_with("input ")).collect()
}

#[test]
fn name_is_scrcpy_and_dry_run_never_checks() {
    let (dev, calls) = make_device("input-name", Policy::Observe);
    let mut input = AndroidInput::new(dev);
    assert_eq!(input.name(), "scrcpy");
    let err = input
        .post(
            &[PlannedEvent::Unicode { text: "x".into() }],
            Mode::DryRun,
            Some(TargetBinding { pid: 1, start_time: 1 }),
        )
        .unwrap_err();
    assert!(err.contains("dry-run"), "{err}");
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn posts_taps_swipes_long_press_scroll_keys_and_text_via_adb_fallback() {
    let (dev, calls) = make_device("input-fallback", Policy::Playground);
    scrcpy::force_adb_input(&dev);
    let mut input = AndroidInput::new(dev.clone());

    input
        .post(
            &[
                PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ],
            Mode::Drive,
            None,
        )
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input tap 100 200");

    input
        .post(
            &[
                PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseMove { x: 300.0, y: 400.0 },
                PlannedEvent::MouseUp { button: Button::Left },
            ],
            Mode::Drive,
            None,
        )
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input swipe 100 200 300 400 300");

    input
        .post(
            &[
                PlannedEvent::MouseMove { x: 50.0, y: 60.0 },
                PlannedEvent::MouseDown { button: Button::Right },
                PlannedEvent::MouseUp { button: Button::Right },
            ],
            Mode::Drive,
            None,
        )
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input swipe 50 60 50 60 600");

    let before_double = input_calls(&calls).len();
    input
        .post(
            &[
                PlannedEvent::MouseMove { x: 10.0, y: 11.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ],
            Mode::Drive,
            None,
        )
        .unwrap();
    let taps: Vec<String> = input_calls(&calls).into_iter().skip(before_double).collect();
    assert_eq!(taps, vec!["input tap 10 11", "input tap 10 11"]);

    let before_scroll = input_calls(&calls).len();
    input
        .post(
            &[
                PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
                PlannedEvent::Scroll { dx: 0, dy: -2 },
            ],
            Mode::Drive,
            None,
        )
        .unwrap();
    let scrolls: Vec<String> = input_calls(&calls).into_iter().skip(before_scroll).collect();
    assert_eq!(scrolls, vec!["input swipe 100 200 100 500 200", "input swipe 100 200 100 500 200"]);

    input
        .post(
            &[PlannedEvent::KeyDown { key: "escape".into() }, PlannedEvent::KeyUp { key: "escape".into() }],
            Mode::Drive,
            None,
        )
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input keyevent 4");

    input
        .post(
            &[PlannedEvent::KeyDown { key: "home".into() }, PlannedEvent::KeyUp { key: "home".into() }],
            Mode::Drive,
            None,
        )
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input keyevent 3");

    input
        .post(&[PlannedEvent::Unicode { text: "hi there".into() }], Mode::Drive, None)
        .unwrap();
    assert_eq!(input_calls(&calls).last().unwrap(), "input text 'hi%sthere'");

    // Every tap went through a fresh focus check and screencap.
    let shells = shell_calls(&calls);
    assert!(shells.iter().filter(|c| *c == "dumpsys window").count() >= 4);
    assert!(calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|a| exec_out_cmd(a))
        .any(|c| c == "screencap -p"));
}

#[test]
fn refuses_middle_click_unknown_key_and_non_ascii_fallback_text() {
    let (dev, calls) = make_device("input-refusals", Policy::Playground);
    scrcpy::force_adb_input(&dev);
    let mut input = AndroidInput::new(dev);

    assert_eq!(
        input.post(&[PlannedEvent::MouseDown { button: Button::Middle }], Mode::Drive, None),
        Err("unsupported_on_android".into())
    );
    assert_eq!(
        input.post(&[PlannedEvent::KeyDown { key: "f13".into() }], Mode::Drive, None),
        Err("unknown_key".into())
    );
    assert_eq!(
        input.post(&[PlannedEvent::Unicode { text: "merhaba ç".into() }], Mode::Drive, None),
        Err("text_unsupported".into())
    );
    assert!(input_calls(&calls).is_empty());
}

#[test]
fn safe_entry_points_refuse_observe_before_touching_the_device() {
    let (dev, calls) = make_device("input-observe", Policy::Observe);
    let err = "policy_refused: observe-only device".to_string();
    assert_eq!(
        freefall_android::input::safe_tap(&dev, 10, 20, None),
        Err(err.clone())
    );
    assert_eq!(
        freefall_android::input::safe_swipe(&dev, (1, 2), (3, 4), 200),
        Err(err.clone())
    );
    assert_eq!(freefall_android::input::safe_key(&dev, 3, 0), Err(err.clone()));
    assert_eq!(freefall_android::input::safe_text(&dev, "hello"), Err(err));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn safe_key_and_safe_text_inject_in_playground_fallback() {
    let (dev, calls) = make_device("input-safe", Policy::Playground);
    scrcpy::force_adb_input(&dev);
    assert_eq!(freefall_android::input::safe_key(&dev, 4, 0), Ok("adb-input"));
    assert_eq!(freefall_android::input::safe_text(&dev, "a b"), Ok("adb-input"));
    assert_eq!(input_calls(&calls), vec!["input keyevent 4", "input text 'a%sb'"]);
}
