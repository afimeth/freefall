//! The client against the real Python brain with the scripted fake model
//! (`fake:demo`), over a loopback WebSocket. Fake OS backends: nothing on
//! this machine is captured or touched.
//!
//! Runs when FREEFALL_PYTHON points at a Python with the brain installed
//! (`make test-clients` sets it); skipped otherwise.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::fakes;
use freefall_client_core::privacy::{AxNode, CaptureScope, TargetBinding};
use freefall_client_core::protocol::{AUTH_HEADER, BrainEvent, MACHINE_HEADER, Mode};
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig, FleetJoin};

const APP: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };

struct FakeBrain {
    child: Child,
    url: String,
}

impl Drop for FakeBrain {
    fn drop(&mut self) {
        drop(self.child.stdin.take()); // the script exits when stdin closes
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn repo() -> PathBuf {
    // No canonicalize: on Windows it yields a \\?\ path some tools reject.
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn brain() -> Option<FakeBrain> {
    brain_with(&[], &[])
}

fn brain_with(args: &[&str], env: &[(&str, &str)]) -> Option<FakeBrain> {
    let Ok(python) = std::env::var("FREEFALL_PYTHON") else {
        eprintln!("skipped: set FREEFALL_PYTHON to a Python with the brain installed");
        return None;
    };
    let root = repo();
    let data = root.join(".scratch/fake-brain");
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(python)
        .arg(root.join("clients/scripts/fake_brain.py"))
        .arg("--data-dir")
        .arg(&data)
        .args(args)
        .envs(env.iter().copied())
        .current_dir(&root)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the fake brain");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port = line.trim().strip_prefix("PORT ").unwrap_or_else(|| panic!("fake brain said {line:?}"));
    Some(FakeBrain { child, url: format!("ws://127.0.0.1:{port}/v1/session") })
}

fn run_demo(c: &mut Client<WsTransport>) {
    c.capture_once().unwrap();
    c.send_text("show me a dry run").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = Instant::now();
    while Instant::now() < deadline {
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(100)).unwrap()
            && t.state == "done"
        {
            return;
        }
        if last.elapsed() > Duration::from_millis(500) {
            c.capture_once().unwrap();
            last = Instant::now();
        }
    }
    panic!("task did not finish: results {:?} log {:?}", c.results, c.log);
}

#[test]
fn dry_run_demo_with_the_real_brain_posts_nothing() {
    let Some(b) = brain() else { return };
    let (backends, h) = fakes::backends(None);
    let t = WsTransport::connect(&b.url, Duration::from_secs(5)).unwrap();
    let mut c = Client::new(ClientConfig::new("freefall-test/0.1"), t, backends);
    let created = c.start(Duration::from_secs(5)).unwrap();
    assert_eq!(created.brain, "freefall/0.2");
    run_demo(&mut c);
    let lines: Vec<&str> = c.results.iter().map(|r| r.cmd_id.as_str()).collect();
    assert!(c.results.len() >= 4, "{lines:?}");
    assert!(c.results.iter().all(|r| r.ok), "{:?}", c.results);
    let click = c.results.iter().find(|r| r.observed.as_ref().is_some_and(|o| o["planned"].to_string().contains("mouse_down")));
    assert!(click.is_some(), "the demo click was planned: {:?}", c.results);
    assert!(c.said.iter().any(|s| s.contains("dry run")), "{:?}", c.said);
    assert!(h.posted.borrow().is_empty(), "dry-run posts nothing");
}

#[test]
fn the_binaries_runner_finishes_the_demo() {
    let Some(b) = brain() else { return };
    let args: Vec<String> = ["--fake", "--brain", &b.url, "--text", "show me a dry run", "--seconds", "20"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let a = freefall_client_core::runner::parse_args(&args).unwrap();
    let out = freefall_client_core::runner::run("freefall-test/0.1", &a, fakes::backends(None).0).unwrap();
    assert!(out[0].starts_with("session s_"), "{out:?}");
    assert!(out.iter().any(|l| l.starts_with("say: ")), "{out:?}");
    assert!(!out.iter().any(|l| l.contains("ok=false") || l.contains("timed out")), "{out:?}");
}

#[test]
fn private_background_demo_with_the_real_brain_stays_on_the_target() {
    let Some(b) = brain() else { return };
    let (backends, h) = fakes::backends(Some(APP));
    h.tree.borrow_mut().push(AxNode {
        role: "button".into(), title: Some("Search".into()), enabled: true, owner: Some(APP),
        rect: [600, 300, 80, 30], ..Default::default()
    });
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private { display: 1, binding: APP, name: "FixtureApp".into() };
    let t = WsTransport::connect(&b.url, Duration::from_secs(5)).unwrap();
    let mut c = Client::new(cfg, t, backends);
    c.start(Duration::from_secs(5)).unwrap();
    run_demo(&mut c);
    assert!(c.results.iter().all(|r| r.ok), "{:?}", c.results);
    let posted = h.posted.borrow();
    assert!(!posted.is_empty(), "background input went to the fake target");
    assert!(posted.iter().all(|(m, _)| *m == Mode::Background));
    assert!(h.ax_reads.borrow().iter().all(|r| *r == APP));
    assert!(!c.log.iter().any(|l| l.starts_with("brain error")), "{:?}", c.log);
}

const BETA_TOKEN: &str = "beefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeef0001";

fn fleet_client(name: &str) -> ClientConfig {
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.fleet = Some(FleetJoin { machine: name.into(), screens: vec![(1, format!("{name}-1"))], requests: true });
    cfg
}

/// Two fake clients on one brain: alpha (the brain host, loopback, no token)
/// and beta (token). "on beta, click Save" typed on alpha runs on beta only.
#[test]
fn fleet_request_from_alpha_runs_on_beta_only() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let Some(b) = brain_with(&["--fleet-machine", "alpha"], &[("FREEFALL_TEST_FLEET_TOKENS", &format!("beta={BETA_TOKEN}"))]) else {
        return;
    };
    let done = Arc::new(AtomicBool::new(false));
    let (url, finished) = (b.url.clone(), done.clone());
    let beta = std::thread::spawn(move || {
        let (backends, h) = fakes::backends(None);
        let headers = [(AUTH_HEADER, format!("Bearer {BETA_TOKEN}")), (MACHINE_HEADER, "beta".to_string())];
        let t = WsTransport::connect_with(&url, &headers, Duration::from_secs(5)).unwrap();
        let mut c = Client::new(fleet_client("beta"), t, backends);
        c.start(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last = Instant::now();
        while !finished.load(Ordering::SeqCst) && Instant::now() < deadline {
            let ev = c.pump(Duration::from_millis(50)).unwrap();
            let commands = matches!(ev, Some(BrainEvent::Commands(_)));
            let focus = matches!(ev, Some(BrainEvent::FleetFocus(f)) if f.active);
            if c.fleet_active && (commands || focus || last.elapsed() > Duration::from_millis(500)) {
                c.capture_once().unwrap();
                last = Instant::now();
            }
        }
        let posted = h.posted.borrow().len();
        (c.results.clone(), c.log.clone(), posted)
    });

    let (backends, h) = fakes::backends(None);
    let t = WsTransport::connect(&b.url, Duration::from_secs(5)).unwrap();
    let mut a = Client::new(fleet_client("alpha"), t, backends);
    a.start(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.roster.as_ref().is_none_or(|r| r.screens.len() < 2) {
        assert!(Instant::now() < deadline, "beta never joined: {:?}", a.log);
        a.pump(Duration::from_millis(50)).unwrap();
    }
    a.send_text("on beta, click Save").unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut finished_on_beta = false;
    while Instant::now() < deadline && !finished_on_beta {
        if let Some(BrainEvent::TaskUpdated(t)) = a.pump(Duration::from_millis(100)).unwrap()
            && t.machine.as_deref() == Some("beta")
            && t.state == "done"
        {
            finished_on_beta = true;
        }
    }
    done.store(true, Ordering::SeqCst);
    let (beta_results, beta_log, beta_posted) = beta.join().unwrap();
    assert!(finished_on_beta, "alpha log {:?}, beta log {beta_log:?}", a.log);
    assert_eq!(a.routed.len(), 1);
    assert_eq!((a.routed[0].machine.as_str(), a.routed[0].text.as_str()), ("beta", "click Save"));
    assert!(a.results.is_empty(), "nothing ran on alpha: {:?}", a.results);
    assert_eq!(*h.grabs.borrow(), 0, "alpha was never focused, so it sent no frames");
    assert!(beta_results.len() >= 4 && beta_results.iter().all(|r| r.ok), "{beta_results:?}");
    assert_eq!(beta_posted, 0, "beta is in dry-run");
    assert!(a.said.iter().any(|s| s.contains("dry run")), "beta's say was relayed: {:?}", a.said);
}
