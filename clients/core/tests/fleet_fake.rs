//! Fleet mode in the client against a scripted brain in memory, fake OS
//! backends: focus, frames, open lines, the fleet object in session.create,
//! and the fleet loop's 401 exit. Nothing on this machine is captured or touched.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use freefall_client_core::backend::{Backends, Capture, Frame};
use freefall_client_core::fakes::{self, FIXTURE_JPEG, FIXTURE_SIZE};
use freefall_client_core::media;
use freefall_client_core::privacy::{CapturePlan, CaptureScope, TargetBinding, WindowInfo};
use freefall_client_core::protocol::*;
use freefall_client_core::runner::{self, Args, RealSetup};
use freefall_client_core::transport::{AUTH_REJECTED, Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig, FleetJoin};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, _, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

/// Two displays side by side; records which display each grab used.
struct TwoScreens {
    grabs: Rc<RefCell<Vec<u32>>>,
    windows: Vec<WindowInfo>,
    owner: Option<TargetBinding>,
}

impl Capture for TwoScreens {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![
            DisplayInfo { id: 1, width_pt: 1280.0, height_pt: 800.0, scale: 1.0, origin: [0.0, 0.0] },
            DisplayInfo { id: 2, width_pt: 1280.0, height_pt: 800.0, scale: 1.0, origin: [1280.0, 0.0] },
        ]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        match display {
            1 => Some([0.0, 0.0, 1280.0, 800.0]),
            2 => Some([1280.0, 0.0, 1280.0, 800.0]),
            _ => None,
        }
    }
    fn windows(&self) -> Vec<WindowInfo> {
        self.windows.clone()
    }
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        self.grabs.borrow_mut().push(display);
        let owner = if plan.keep.is_some() { self.owner } else { None };
        Ok(Frame { jpeg: FIXTURE_JPEG.to_vec(), width: FIXTURE_SIZE[0], height: FIXTURE_SIZE[1], owner })
    }
}

fn backends(private: bool) -> (Backends, Rc<RefCell<Vec<u32>>>) {
    let (mut b, _h) = fakes::backends(private.then_some(APP));
    let grabs = Rc::new(RefCell::new(Vec::new()));
    let windows = if private { vec![WindowInfo { owner: APP, rect: [100.0, 100.0, 800.0, 500.0], on_screen: true }] } else { vec![] };
    b.capture = Box::new(TwoScreens { grabs: grabs.clone(), windows, owner: private.then_some(APP) });
    (b, grabs)
}

fn join(requests: bool) -> FleetJoin {
    FleetJoin { machine: "monster".into(), screens: vec![(1, "DP-1".into()), (2, "HDMI-A-1".into())], requests }
}

fn session(cfg: ClientConfig, private: bool) -> (Client<MemTransport>, Brain, Value, Rc<RefCell<Vec<u32>>>) {
    let (client_end, brain_end) = mem_pair();
    let (b, grabs) = backends(private);
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, b);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    (c, brain, create, grabs)
}

fn fleet_cfg(mode: Mode, private: bool) -> ClientConfig {
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    cfg.fleet = Some(join(true));
    if private {
        cfg.scope = CaptureScope::Private { display: 1, binding: APP, name: "FixtureApp".into() };
    }
    cfg
}

#[test]
fn fleet_capability_and_object_appear_only_when_configured() {
    let (_c, _b, create, _) = session(ClientConfig::new("freefall-test/0.1"), false);
    assert!(create.get("fleet").is_none());
    assert!(!create["capabilities"].as_array().unwrap().contains(&json!("fleet")));

    let (_c, _b, create, _) = session(fleet_cfg(Mode::DryRun, false), false);
    assert_eq!(create["fleet"], json!({"v": 1, "machine": "monster",
        "screens": [{"display": 1, "name": "DP-1"}, {"display": 2, "name": "HDMI-A-1"}]}));
    assert!(create["capabilities"].as_array().unwrap().contains(&json!("fleet")));

    let mut cfg = fleet_cfg(Mode::DryRun, false);
    cfg.fleet = Some(join(false));
    let (_c, _b, create, _) = session(cfg, false);
    assert_eq!(create["fleet"]["requests"], json!(false));
}

#[test]
fn focus_switches_the_display_and_starts_or_stops_frames() {
    let (mut c, mut brain, _, grabs) = session(fleet_cfg(Mode::DryRun, false), false);
    assert!(!c.capture_once().unwrap(), "no frames before the brain focuses this machine");
    assert!(brain.idle() && grabs.borrow().is_empty());

    brain.say("fleet.focus", json!({"v": 1, "display": 2, "active": true}));
    assert!(matches!(c.pump(T).unwrap(), Some(BrainEvent::FleetFocus(_))));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(brain.expect("media.frame.meta")["display"], json!(2));
    assert_eq!(*grabs.borrow(), vec![2]);

    brain.say("fleet.focus", json!({"v": 1, "display": 9, "active": true}));
    c.pump(T).unwrap();
    assert_eq!(c.cfg.scope, CaptureScope::FullScreen { display: 2 }, "an unknown display keeps the current one");

    brain.say("fleet.focus", json!({"v": 1, "display": 2, "active": false}));
    c.pump(T).unwrap();
    assert!(!c.capture_once().unwrap(), "frames stop when focus ends");
    assert!(brain.idle());

    // Roster, ask and routed are logged; the question also comes as a say.
    brain.say("fleet.roster", json!({"v": 1, "self": "monster", "screens": [
        {"machine": "monster", "display": 1, "name": "DP-1", "width_pt": 1280, "height_pt": 800, "busy": false}]}));
    brain.say("fleet.ask", json!({"v": 1, "ask_id": "ask_1", "question": "Which screen: monster (DP-1) or msi (eDP-1)?", "options": []}));
    brain.say("say", json!({"text": "Which screen: monster (DP-1) or msi (eDP-1)?"}));
    brain.say("fleet.routed", json!({"v": 1, "task_id": 3, "machine": "msi", "display": 1, "text": "open Kate"}));
    brain.say("say", json!({"text": "Kate is open.", "machine": "msi"}));
    for _ in 0..5 {
        c.pump(T).unwrap();
    }
    assert_eq!(c.roster.as_ref().unwrap().self_machine, "monster");
    assert_eq!(c.asks[0].ask_id, "ask_1");
    assert_eq!(c.routed[0].machine, "msi");
    assert_eq!(c.said.len(), 2);
    c.send_choice("ask_1", "msi", 1).unwrap();
    assert_eq!(brain.expect("fleet.choice"), json!({"ask_id": "ask_1", "machine": "msi", "display": 1}));
}

#[test]
fn private_mode_ignores_the_focus_display_but_follows_active() {
    let (mut c, mut brain, _, grabs) = session(fleet_cfg(Mode::DryRun, true), true);
    brain.say("fleet.focus", json!({"v": 1, "display": 2, "active": true}));
    c.pump(T).unwrap();
    assert!(matches!(c.cfg.scope, CaptureScope::Private { display: 1, binding: APP, .. }));
    assert!(c.capture_once().unwrap());
    assert_eq!(*grabs.borrow(), vec![1]);
}

#[test]
fn focus_without_fleet_config_never_gates_frames() {
    let (mut c, mut brain, _, _) = session(ClientConfig::new("freefall-test/0.1"), false);
    assert!(c.capture_once().unwrap(), "an ordinary client streams as before");
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.say("fleet.focus", json!({"v": 1, "display": 1, "active": false}));
    c.pump(T).unwrap();
    assert!(c.capture_once().unwrap());
}

static LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn launcher(name: &str) -> Result<&'static str, String> {
    LAUNCHED.lock().unwrap().push(name.to_string());
    Ok("noop")
}

fn open(c: &mut Client<MemTransport>, brain: &mut Brain, line: &str, mode: &str) -> Value {
    brain.say("computer.commands", json!({"cmds": [{"cmd_id": "c1", "line": line, "frame_seq": 1, "mode": mode}]}));
    c.pump(T).unwrap();
    brain.expect("computer.command.results")["results"][0].clone()
}

#[test]
fn open_plans_in_dry_run_and_uses_the_launcher_otherwise() {
    let (mut c, mut brain, _, _) = session(fleet_cfg(Mode::DryRun, false), false);
    let r = open(&mut c, &mut brain, r#"open "Kate""#, "dry-run");
    assert_eq!(r["observed"], json!({"via": "dry-run", "planned": ["open Kate"]}));
    let r = open(&mut c, &mut brain, "open Kate", "dry-run");
    assert!(r["error"].as_str().unwrap().starts_with("bad_command"));

    // Background, bound to FixtureApp: only that app may be opened.
    let mut cfg = fleet_cfg(Mode::Background, true);
    cfg.launcher = Some(launcher);
    let (mut c, mut brain, _, _) = session(cfg, true);
    let r = open(&mut c, &mut brain, r#"open "FixtureApp""#, "background");
    assert_eq!((r["ok"].clone(), r["observed"].clone()), (json!(true), json!({"via": "noop"})));
    assert_eq!(*LAUNCHED.lock().unwrap(), vec!["FixtureApp".to_string()]);
    let r = open(&mut c, &mut brain, r#"open "Terminal""#, "background");
    assert_eq!(r["error"], json!("off_target_app"));
    let r = open(&mut c, &mut brain, r#"open "FixtureApp""#, "drive");
    assert!(r["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert_eq!(LAUNCHED.lock().unwrap().len(), 1);

    // Without a launcher.
    let (mut c, mut brain, _, _) = session(fleet_cfg(Mode::Background, true), true);
    let r = open(&mut c, &mut brain, r#"open "FixtureApp""#, "background");
    assert_eq!(r["error"], json!("bad_command: open is not supported by this client"));
    // Full screen background has no target: refused before the launcher.
    let mut cfg = fleet_cfg(Mode::Background, false);
    cfg.launcher = Some(launcher);
    let (mut c, mut brain, _, _) = session(cfg, false);
    assert_eq!(open(&mut c, &mut brain, r#"open "Kate""#, "background")["error"], json!("no_target_app"));
}

fn token_file(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("freefall-fleet-token-{tag}-{}", std::process::id()));
    std::fs::write(&p, "ab".repeat(32)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    p
}

#[test]
fn the_fleet_loop_stops_on_401_without_retrying() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).unwrap();
        s.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        listener.accept().is_err() // no second attempt
    });
    let token = token_file("401");
    let a = Args {
        brain: format!("ws://127.0.0.1:{port}/v1/session"),
        text: Some("hi".into()),
        seconds: 10,
        fleet: true,
        fake: true,
        machine: Some("monster".into()),
        token_file: Some(token.clone()),
        ..Args::default()
    };
    let started = std::time::Instant::now();
    let err = runner_fleet(&a).unwrap_err();
    assert_eq!(err, AUTH_REJECTED);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(server.join().unwrap(), "no retry after 401");
    std::fs::remove_file(token).ok();
}

#[test]
fn the_fleet_loop_refuses_a_remote_brain_without_a_token() {
    let a = Args {
        brain: "ws://100.92.190.20:8767/v1/session".into(),
        text: Some("hi".into()),
        fleet: true,
        fake: true,
        machine: Some("monster".into()),
        token_file: None,
        ..Args::default()
    };
    // No token file at the default path is assumed on test machines; with one,
    // this still fails fast for the 192.168 brain below.
    let lan = Args { brain: "ws://192.168.1.20:8767/v1/session".into(), token_file: Some(token_file("lan")), ..a.clone() };
    let e = runner_fleet(&lan).unwrap_err();
    assert!(e.contains("tailnet"), "{e}");
    assert!(!e.contains(&"ab".repeat(32)));
    if runner::config_path("fleet-token").is_none_or(|p| !p.exists()) {
        assert!(runner_fleet(&a).unwrap_err().contains("token"));
    }
}

fn runner_fleet(a: &Args) -> Result<(), String> {
    freefall_client_core::fleet::run_fleet("freefall-test/0.1", a, RealSetup::fake(a))
}
