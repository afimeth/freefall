//! The fleet client loop: one machine of a brain's fleet (docs/n4-fleet.md).
//!
//! - Connects with `Authorization: Bearer <token>` and `X-Freefall-Machine`
//!   when it has a token (a brain on another machine always needs one; the
//!   brain host's own client may join over loopback without it).
//! - Sends `session.create` with `fleet` and capability `fleet`, then streams
//!   no frames until the brain focuses it (`fleet.focus{active: true}`); then a
//!   frame every second and right after each command batch, until
//!   `active: false`.
//! - Runs commands as any client does (mode gate, Private-mode binding, Esc).
//! - `--text` sends one request and exits when it ends; otherwise every stdin
//!   line is a request, and the loop runs until it is stopped.
//! - Reconnects on close or error with back-off 1, 2, 4, 8, 16, 30 s (±20 %),
//!   reset after 60 s connected; a new session each time. HTTP 401 is not
//!   retried: [`AUTH_REJECTED`], and the runner exits with code 3. Neither is
//!   a capture that ended for good ([`CAPTURE_ENDED`]): the loop stops.

use std::io::BufRead;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::backend::CAPTURE_ENDED;
use crate::protocol::{BrainEvent, MACHINE_HEADER, AUTH_HEADER};
use crate::runner::{Args, RealSetup, client_config, config_path, default_machine, read_token};
use crate::session::{Client, FleetJoin};
use crate::transport::{AUTH_REJECTED, Transport, WsTransport, remote_addr};

pub const BACKOFF_S: [u64; 6] = [1, 2, 4, 8, 16, 30];
pub const RESET_AFTER: Duration = Duration::from_secs(60);
pub const FRAME_EVERY: Duration = Duration::from_secs(1);

/// The wait before reconnect attempt `attempt` (0-based); `jitter` in -1..=1 scales ±20 %.
pub fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = BACKOFF_S[(attempt as usize).min(BACKOFF_S.len() - 1)] as f64;
    Duration::from_secs_f64(base * (1.0 + 0.2 * jitter.clamp(-1.0, 1.0)))
}

fn jitter() -> f64 {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    (n % 2001) as f64 / 1000.0 - 1.0
}

/// The fleet membership and upgrade headers for these args. The token is read
/// from `--token-file`, else from ~/.config/freefall/fleet-token when present.
/// Upgrade headers: (name, value).
pub type Headers = Vec<(&'static str, String)>;

pub fn fleet_join(a: &Args, setup: &RealSetup) -> Result<(FleetJoin, Headers), String> {
    let machine = a
        .machine
        .clone()
        .or_else(default_machine)
        .ok_or("this host name is not a valid machine name: pass --machine NAME")?;
    let token = match &a.token_file {
        Some(p) => Some(read_token(p)?),
        None => match config_path("fleet-token") {
            Some(p) if p.exists() => Some(read_token(&p)?),
            _ => None,
        },
    };
    let mut screens = setup.screen_names.clone();
    if screens.is_empty() {
        screens = setup.backends.capture.displays().iter().map(|d| (d.id, format!("screen-{}", d.id))).collect();
    }
    screens.truncate(16);
    let headers = match token {
        Some(t) => vec![(AUTH_HEADER, format!("Bearer {t}")), (MACHINE_HEADER, machine.clone())],
        None => Vec::new(),
    };
    Ok((FleetJoin { machine, screens, requests: a.requests }, headers))
}

fn stdin_lines() -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim().to_string();
            if !line.is_empty() && tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// How one connection ended.
enum Ended {
    /// `--text`: the request finished (or time ran out).
    Finished,
}

/// Run as a fleet member until stopped (or, with `--text`, until the request ends).
pub fn run_fleet(client_name: &str, a: &Args, setup: RealSetup) -> Result<(), String> {
    let (join, headers) = fleet_join(a, &setup)?;
    // A policy refusal (no token for a remote brain, not on the tailnet, a bad
    // URL) will not fix itself: stop now. A name that does not resolve yet may.
    let token = headers.first().and_then(|(_, v)| v.strip_prefix("Bearer "));
    if let Err(e) = remote_addr(&a.brain, token, a.allow_remote_brain)
        && !e.starts_with("bad brain address")
    {
        return Err(e);
    }
    let mut cfg = client_config(client_name, a, setup.binding, setup.launcher);
    cfg.fleet = Some(join.clone());
    let lines = (a.text.is_none() && a.requests).then(stdin_lines);
    let deadline = a.text.as_ref().map(|_| Instant::now() + Duration::from_secs(a.seconds));
    println!("fleet: {} with {} screen(s), brain {}", join.machine, join.screens.len(), a.brain);
    let mut backends = Some(setup.backends);
    let mut attempt = 0u32;
    let mut text = a.text.clone();
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            println!("timed out before the task ended");
            return Ok(());
        }
        let t = match WsTransport::connect_checked(&a.brain, &headers, Duration::from_secs(5), a.allow_remote_brain) {
            Ok(t) => t,
            Err(e) if e == AUTH_REJECTED => return Err(e),
            Err(e) => {
                let wait = backoff(attempt, jitter());
                eprintln!("fleet: {e}; retrying in {:.1}s", wait.as_secs_f64());
                std::thread::sleep(wait);
                attempt += 1;
                continue;
            }
        };
        let mut c = Client::new(cfg.clone(), t, backends.take().expect("backends"));
        let connected = Instant::now();
        let r = session(&mut c, &mut text, lines.as_ref(), deadline);
        backends = Some(c.into_backends());
        match r {
            Ok(Ended::Finished) => return Ok(()),
            Err(e) if is_fatal(&e) => return Err(e),
            Err(e) => {
                if connected.elapsed() >= RESET_AFTER {
                    attempt = 0;
                }
                let wait = backoff(attempt, jitter());
                eprintln!("fleet: {e}; reconnecting in {:.1}s", wait.as_secs_f64());
                std::thread::sleep(wait);
                attempt += 1;
            }
        }
    }
}

/// A session error that a reconnect cannot fix (the capture is gone).
pub fn is_fatal(e: &str) -> bool {
    e.starts_with(CAPTURE_ENDED)
}

/// One connected session. Err when the connection ends.
fn session<T: Transport>(
    c: &mut Client<T>,
    text: &mut Option<String>,
    lines: Option<&Receiver<String>>,
    deadline: Option<Instant>,
) -> Result<Ended, String> {
    let created = c.start(Duration::from_secs(5))?;
    println!("session {} with {}", created.session, created.brain);
    let waiting = text.is_some();
    if let Some(t) = text.take() {
        c.send_text(&t)?;
    }
    let mut last_frame: Option<Instant> = None;
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            println!("timed out before the task ended");
            return Ok(Ended::Finished);
        }
        if let Some(rx) = lines {
            match rx.try_recv() {
                Ok(line) => c.send_text(&line)?,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
            }
        }
        let event = c.pump(Duration::from_millis(100))?;
        let mut frame_now = false;
        match &event {
            Some(BrainEvent::Say(s)) => println!("say{}: {}", from(&s.machine), s.text),
            Some(BrainEvent::Error(e)) => {
                println!("error{} {}: {}", from(&e.machine), e.code, e.message);
                if waiting && e.code.starts_with("fleet_") {
                    return Ok(Ended::Finished);
                }
            }
            Some(BrainEvent::FleetRouted(r)) => println!("routed to {}:{}: {}", r.machine, r.display, r.text),
            Some(BrainEvent::FleetAsk(q)) => println!("ask: {}", q.question),
            Some(BrainEvent::FleetFocus(f)) => {
                println!("focus display {} {}", f.display, if f.active { "on" } else { "off" });
                frame_now = f.active;
            }
            Some(BrainEvent::Commands(_)) => frame_now = true,
            Some(BrainEvent::TaskUpdated(t)) if waiting && matches!(t.state.as_str(), "done" | "stopped") => {
                println!("task {}{}: {}", t.state, from(&t.machine), t.title);
                for r in &c.results {
                    println!("{} ok={} {}", r.cmd_id, r.ok, r.error.clone().unwrap_or_default());
                }
                return Ok(Ended::Finished);
            }
            _ => {}
        }
        if c.fleet_active && (frame_now || last_frame.is_none_or(|t| t.elapsed() >= FRAME_EVERY)) {
            c.capture_once()?;
            last_frame = Some(Instant::now());
        } else if !c.fleet_active {
            last_frame = None;
        }
    }
}

fn from(machine: &Option<String>) -> String {
    machine.as_ref().map(|m| format!(" [{m}]")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ended_capture_stops_the_loop_a_lost_connection_does_not() {
        assert!(is_fatal("capture_ended: the screen stream ended (unconnected)"));
        assert!(!is_fatal("connection closed"));
        assert!(!is_fatal("capture_stale: no frame from the screen stream yet"));
    }

    #[test]
    fn backoff_doubles_to_thirty_seconds_with_twenty_percent_jitter() {
        let secs: Vec<u64> = (0..8).map(|i| backoff(i, 0.0).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(backoff(5, 1.0), Duration::from_secs(36));
        assert_eq!(backoff(0, -1.0), Duration::from_millis(800));
        assert_eq!(backoff(0, 7.0), Duration::from_millis(1200), "jitter is clamped");
        for _ in 0..50 {
            let j = jitter();
            assert!((-1.0..=1.0).contains(&j));
        }
    }
}
