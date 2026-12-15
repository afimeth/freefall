//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.
//!
//! Fleet mode (`ClientConfig::fleet`): the client joins a fleet as one
//! machine, streams frames only while the brain has focused it
//! (`fleet.focus`), and logs the roster, questions and routes it is told about.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

/// Runs an `open "App"` line: launches or brings forward an installed app by
/// name (never an arbitrary command line). Returns the `observed.via` value.
pub type Launcher = fn(&str) -> Result<&'static str, String>;

/// Fleet membership announced in session.create.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetJoin {
    /// The machine name, `^[a-z0-9][a-z0-9-]{0,31}$`.
    pub machine: String,
    /// (display id, output name) per display, e.g. (1, "DP-1").
    pub screens: Vec<(u32, String)>,
    /// May requests typed here be routed to other machines?
    pub requests: bool,
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// Some: join a fleet (capability `fleet`, frames only while focused).
    pub fleet: Option<FleetJoin>,
    /// Some: `open "App"` lines run through it outside dry-run.
    pub launcher: Option<Launcher>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            fleet: None,
            launcher: None,
        }
    }
}

/// Loose app-name match, the brain's `same_app` rule: "Kate" matches
/// "org.kde.kate", "Chrome" matches "Google Chrome".
pub fn same_app(opened: &str, target: &str) -> bool {
    let a = opened.trim().to_lowercase();
    let b = target.trim().to_lowercase();
    !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a))
}

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    in_flight: Vec<String>,
    stopped: bool,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Fleet: frames flow only while true (set by `fleet.focus`).
    pub fleet_active: bool,
    pub roster: Option<FleetRoster>,
    pub asks: Vec<FleetAsk>,
    pub routed: Vec<FleetRouted>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            in_flight: Vec::new(),
            stopped: false,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            fleet_active: false,
            roster: None,
            asks: Vec::new(),
            routed: Vec::new(),
        }
    }

    /// Give the backends back (a fleet client keeps its capture and input
    /// sessions across reconnects).
    pub fn into_backends(self) -> Backends {
        self.b
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        let fleet = self.cfg.fleet.as_ref().map(|f| FleetCreate {
            v: 1,
            machine: f.machine.clone(),
            screens: f.screens.iter().map(|(display, name)| FleetScreenName { display: *display, name: name.clone() }).collect(),
            requests: (!f.requests).then_some(false),
        });
        if fleet.is_some() {
            capabilities.push(FLEET_CAPABILITY.to_string());
        }
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays: self.b.capture.displays(),
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode == Mode::DryRun { "dry-run".into() } else { self.b.input.name().into() },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            fleet,
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Answer a `fleet.ask` from a UI (text and voice answers go through `send_text`).
    pub fn send_choice(&mut self, ask_id: &str, machine: &str, display: u32) -> Result<(), String> {
        self.send(ev::FLEET_CHOICE, &FleetChoice { ask_id: ask_id.into(), machine: machine.into(), display })
    }

    /// May this client send frames now? Always outside fleet mode; in a fleet
    /// only while the brain has focused it.
    pub fn frames_allowed(&self) -> bool {
        self.cfg.fleet.is_none() || self.fleet_active
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() || !self.frames_allowed() {
            return Ok(false);
        }
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log.push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t.send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((seq, Mapping { region: plan.region, frame: size }));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements { table, frame_seq: seq, frame: size, elements: None, truncated: None, unchanged: Some(true) },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let text = match self.t.recv(timeout)? {
            None | Some(Incoming::Binary(_)) => return Ok(None), // agent voice: not in this skeleton
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => self.labels.push(l.label.clone()),
            BrainEvent::Say(s) => self.said.push(s.text.clone()),
            BrainEvent::Error(e) => self.log.push(format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                self.in_flight = c.cmds.iter().map(|c| c.cmd_id.clone()).collect();
                let results: Vec<CommandResult> = c.cmds.iter().map(|c| self.execute(c)).collect();
                self.in_flight.clear();
                self.results.extend(results.iter().cloned());
                self.send(ev::COMMAND_RESULTS, &CommandResults { results })?;
            }
            BrainEvent::ConfirmRequest(r) => {
                let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: r.confirm_id.clone(), approved })?;
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(ev::AX_RESULT, &AxResult { query_id: q.query_id.clone(), app, elements, frame })?;
            }
            BrainEvent::FleetFocus(f) => {
                // Full screen follows the brain's display; Private mode keeps its binding.
                if let CaptureScope::FullScreen { display } = &mut self.cfg.scope {
                    if self.b.capture.display_bounds(f.display).is_some() {
                        *display = f.display;
                    } else {
                        self.log.push(format!("fleet.focus: unknown display {}", f.display));
                    }
                }
                self.fleet_active = f.active && self.cfg.fleet.is_some();
                self.log.push(format!("fleet focus display {} active {}", f.display, f.active));
            }
            BrainEvent::FleetRoster(r) => {
                let names: Vec<String> = r.screens.iter().map(|s| format!("{}:{} {}", s.machine, s.display, s.name)).collect();
                self.log.push(format!("fleet roster: {}", names.join(", ")));
                self.roster = Some(r.clone());
            }
            BrainEvent::FleetAsk(a) => {
                self.log.push(format!("fleet ask {}: {}", a.ask_id, a.question)); // the say carries it too
                self.asks.push(a.clone());
            }
            BrainEvent::FleetRouted(r) => {
                self.log.push(format!("fleet routed to {}:{}: {}", r.machine, r.display, r.text));
                self.routed.push(r.clone());
            }
            BrainEvent::TaskUpdated(_) | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult { cmd_id: c.cmd_id.clone(), ok: true, at, error: None, observed: Some(observed) },
            Err(error) => CommandResult { cmd_id: c.cmd_id.clone(), ok: false, at, error: Some(error), observed: None },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        if let Some(open) = lines::parse_open(&c.line) {
            let name = open.map_err(|e| format!("bad_command: {e}"))?;
            return self.run_open(c, &name);
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self.frames.iter().find(|(s, _)| *s == seq).map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        let via = self.b.input.post(&events, self.cfg.mode, target)?;
        Ok(json!({ "via": via }))
    }

    /// `open "App"`: planned in dry-run; otherwise the launcher, and in
    /// background mode only the session's own target app.
    fn run_open(&mut self, c: &WireCommand, name: &str) -> Result<Value, String> {
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": [format!("open {name}")] }));
        }
        if self.cfg.mode == Mode::Background {
            let ok = match &self.cfg.scope {
                CaptureScope::Private { name: target_name, .. } => same_app(name, target_name),
                CaptureScope::FullScreen { .. } => false,
            };
            if !ok {
                return Err("off_target_app".into());
            }
        }
        let launch = self.cfg.launcher.ok_or("bad_command: open is not supported by this client")?;
        let via = launch(name)?;
        Ok(json!({ "via": via }))
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (e.title.as_ref(), e.label.as_ref(), e.placeholder.as_ref(), e.id.as_ref())
                    == (el.title.as_ref(), el.label.as_ref(), el.placeholder.as_ref(), el.id.as_ref())
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let busy = !self.in_flight.is_empty();
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                self.stopped = true;
                NackScope::Escape
            }
        };
        let nack = InputNack { scope, cmd_ids: self.in_flight.clone(), released: Vec::new() };
        self.send(ev::INPUT_NACK, &nack)?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(&mut self, held: Vec<String>, pointer: Point, frontmost: Option<TargetBinding>) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }
}
