//! `LinuxInput` routing with mock backends: no portal, no device, no AT-SPI.
#![cfg(target_os = "linux")]

use std::cell::RefCell;
use std::rc::Rc;

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_linux::input::{BackgroundPoster, DriveBackend, DriveSink, FrontCheck, LinuxInput, LinuxInputConfig, NOT_IN_FRONT};

#[derive(Default, Clone)]
struct Log(Rc<RefCell<Vec<String>>>);

struct MockPortal(Log);
impl DriveSink for MockPortal {
    fn send(&mut self, events: &[PlannedEvent]) -> Result<(), String> {
        self.0.0.borrow_mut().extend(events.iter().map(|e| format!("portal {e}")));
        Ok(())
    }
}

struct MockPoster(Log);
impl BackgroundPoster for MockPoster {
    fn post(&mut self, events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
        self.0.0.borrow_mut().extend(events.iter().map(|e| format!("ax pid={} {e}", target.pid)));
        Ok("ax-press")
    }
}

const T: TargetBinding = TargetBinding { pid: 4242, start_time: 99 };

fn click() -> Vec<PlannedEvent> {
    vec![
        PlannedEvent::MouseMove { x: 10.0, y: 20.0 },
        PlannedEvent::MouseDown { button: Button::Left },
        PlannedEvent::MouseUp { button: Button::Left },
    ]
}

fn input(mode: Mode, backend: DriveBackend, log: &Log, poster: bool) -> LinuxInput {
    let sink: Option<Box<dyn DriveSink>> = (mode == Mode::Drive).then(|| Box::new(MockPortal(log.clone())) as _);
    let bg: Option<Box<dyn BackgroundPoster>> = poster.then(|| Box::new(MockPoster(log.clone())) as _);
    LinuxInput::with_sink(mode, backend, sink, bg)
}

#[test]
fn drive_goes_to_the_portal() {
    let log = Log::default();
    let mut i = input(Mode::Drive, DriveBackend::Portal, &log, true);
    assert_eq!(i.name(), "portal-remote-desktop");
    assert_eq!(i.post(&click(), Mode::Drive, None), Ok("hid-events"));
    assert_eq!(i.post(&click(), Mode::Drive, Some(T)), Ok("hid-events"));
    let got = log.0.borrow();
    assert_eq!(got.len(), 6);
    assert!(got.iter().all(|l| l.starts_with("portal ")), "{got:?}");
    assert_eq!(input(Mode::Drive, DriveBackend::Uinput, &Log::default(), false).name(), "uinput");
}

struct Front(Rc<RefCell<bool>>);
impl FrontCheck for Front {
    fn is_front(&self, target: TargetBinding) -> Result<bool, String> {
        assert_eq!(target, T);
        Ok(*self.0.borrow())
    }
}

#[test]
fn drive_with_a_target_needs_it_in_front() {
    let log = Log::default();
    let front = Rc::new(RefCell::new(false));
    let mut i = input(Mode::Drive, DriveBackend::Portal, &log, false).with_front_check(Box::new(Front(front.clone())));
    // Another window is in front: nothing is posted.
    assert_eq!(i.post(&click(), Mode::Drive, Some(T)), Err(NOT_IN_FRONT.to_string()));
    assert!(log.0.borrow().is_empty());
    // Full-screen drive (no target) is not limited to one app.
    assert_eq!(i.post(&click(), Mode::Drive, None), Ok("hid-events"));
    *front.borrow_mut() = true;
    assert_eq!(i.post(&click(), Mode::Drive, Some(T)), Ok("hid-events"));
    assert_eq!(log.0.borrow().len(), 6);
}

#[test]
fn background_needs_a_target_and_a_poster() {
    let log = Log::default();
    let mut i = input(Mode::Background, DriveBackend::Portal, &log, true);
    assert_eq!(i.name(), "at-spi-actions");
    assert_eq!(i.post(&click(), Mode::Background, None), Err("no_target_app".into()));
    assert!(log.0.borrow().is_empty());
    assert_eq!(i.post(&click(), Mode::Background, Some(T)), Ok("ax-press"));
    assert_eq!(log.0.borrow()[0], "ax pid=4242 mouse_move 10.0 20.0");
    assert!(log.0.borrow().iter().all(|l| !l.starts_with("portal")));

    let mut none = input(Mode::Background, DriveBackend::Portal, &Log::default(), false);
    assert_eq!(none.post(&click(), Mode::Background, Some(T)), Err("bad_command: background mode needs AT-SPI".into()));
}

#[test]
fn dry_run_never_reaches_a_backend() {
    let log = Log::default();
    let mut i = input(Mode::DryRun, DriveBackend::Portal, &log, true);
    assert!(i.post(&click(), Mode::DryRun, Some(T)).is_err());
    // A drive backend never takes a dry-run (or background) batch either.
    let mut d = input(Mode::Drive, DriveBackend::Portal, &log, true);
    assert!(d.post(&click(), Mode::DryRun, None).is_err());
    assert!(d.post(&click(), Mode::Background, Some(T)).is_err());
    assert!(log.0.borrow().is_empty(), "{:?}", log.0.borrow());
}

#[test]
fn new_opens_nothing_outside_drive_mode() {
    // Background and dry-run never start a portal session or open uinput.
    for mode in [Mode::DryRun, Mode::Background] {
        let cfg = LinuxInputConfig {
            mode,
            drive: Some(DriveBackend::Uinput),
            token_dir: std::env::temp_dir().join("ff-input-never-used"),
            interactive: false,
        };
        let i = LinuxInput::new(cfg, None).expect("no backend opened");
        assert_eq!(i.name(), if mode == Mode::Background { "at-spi-actions" } else { "uinput" });
    }
    assert!(!std::env::temp_dir().join("ff-input-never-used").exists());
}

#[test]
fn drive_without_approval_on_an_unattended_machine_fails_fast() {
    let dir = std::env::temp_dir().join(format!("ff-input-noapproval-{}", std::process::id()));
    let cfg = LinuxInputConfig { mode: Mode::Drive, drive: None, token_dir: dir.clone(), interactive: false };
    let err = LinuxInput::new(cfg, None).err().expect("must refuse");
    assert!(err.contains("one-time approval"), "{err}");
    assert!(!dir.exists());
}
