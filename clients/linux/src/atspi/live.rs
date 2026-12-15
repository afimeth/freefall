//! The live AT-SPI backend (Linux): the pure walk, coordinates and action
//! choices of the sibling modules, over a blocking zbus connection to the
//! a11y bus. Object paths are used within one call only, never cached across
//! frames.

use std::rc::Rc;

use atspi::{CoordType, Interface, State};
use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, ProcessProbe, TargetBinding};
use freefall_client_core::protocol::AxElement;
use zbus::blocking::Connection;

use super::act::{self, ClickKind, InsertVia};
use super::background::AtspiBackground;
use super::bus::{self, Obj};
use super::tree::{self, CAPS, Caps, Placement, RawNode, Source, Walk};
use super::{WindowGeometry, coords, to_ax};

/// Text read per node, at most (a whole document is not an element value).
const MAX_TEXT_CHARS: i32 = 1000;
/// Steps for `GetAccessibleAtPoint` descent and the parent climb.
const MAX_STEPS: usize = 64;

struct DbusSource<'a> {
    conn: &'a Connection,
    root: Obj,
}

impl Source for DbusSource<'_> {
    type Id = Obj;

    fn node(&mut self, o: &Obj) -> Option<RawNode<Obj>> {
        let acc = bus::accessible(self.conn, o).ok()?;
        let state = acc.get_state().ok()?;
        let showing = state.contains(State::Showing);
        if !showing && *o != self.root {
            // Skipped with its subtree: read nothing more.
            return Some(RawNode { showing: false, ..Default::default() });
        }
        let ifaces = acc.get_interfaces().ok()?;
        let extents = if ifaces.contains(Interface::Component) {
            bus::component(self.conn, o)
                .ok()
                .and_then(|c| c.get_extents(CoordType::Window).ok())
                .map(|(x, y, w, h)| [x as i64, y as i64, w as i64, h as i64])
        } else {
            None
        };
        Some(RawNode {
            role_name: acc.get_role_name().ok()?,
            name: acc.name().unwrap_or_default(),
            description: acc.description().unwrap_or_default(),
            enabled: state.contains(State::Enabled) || state.contains(State::Sensitive),
            showing,
            focused: state.contains(State::Focused),
            has_text: ifaces.contains(Interface::Text),
            editable: ifaces.contains(Interface::EditableText),
            actionable: ifaces.contains(Interface::Action),
            extents,
            children: acc.get_children().unwrap_or_default().iter().filter_map(Obj::from_ref).collect(),
        })
    }

    fn text(&mut self, o: &Obj) -> Option<String> {
        let t = bus::text(self.conn, o).ok()?;
        let n = t.character_count().ok()?.clamp(0, MAX_TEXT_CHARS);
        t.get_text(0, n).ok()
    }

    // The app answers one call at a time, but round trips overlap: a batch
    // is read by a few threads on the same connection.
    fn nodes(&mut self, ids: &[Obj]) -> Vec<Option<RawNode<Obj>>> {
        self.parallel(ids, |s, o| s.node(o))
    }

    fn texts(&mut self, ids: &[Obj]) -> Vec<Option<String>> {
        self.parallel(ids, |s, o| s.text(o))
    }
}

/// Reader threads per batch.
const READERS: usize = 6;

impl DbusSource<'_> {
    fn parallel<T: Send>(&self, ids: &[Obj], f: impl Fn(&mut DbusSource<'_>, &Obj) -> Option<T> + Sync) -> Vec<Option<T>> {
        if ids.len() < 2 {
            let mut me = DbusSource { conn: self.conn, root: self.root.clone() };
            return ids.iter().map(|o| f(&mut me, o)).collect();
        }
        let per = ids.len().div_ceil(READERS);
        std::thread::scope(|scope| {
            let handles: Vec<_> = ids
                .chunks(per)
                .map(|chunk| {
                    let f = &f;
                    let (conn, root) = (self.conn, self.root.clone());
                    let h = scope.spawn(move || {
                        let mut me = DbusSource { conn, root };
                        chunk.iter().map(|o| f(&mut me, o)).collect::<Vec<_>>()
                    });
                    (chunk.len(), h)
                })
                .collect();
            // A reader that panicked reads as vanished nodes; order is kept.
            handles
                .into_iter()
                .flat_map(|(n, h)| h.join().unwrap_or_else(|_| (0..n).map(|_| None).collect()))
                .collect()
        })
    }
}

/// The app object, its walk, and each toplevel's placement.
type Walked3 = (Obj, Walk<Obj>, Vec<Option<Placement>>);

/// State shared by the backend and its Background poster.
#[derive(Clone)]
pub(crate) struct Shared {
    conn: Connection,
    geom: Rc<dyn WindowGeometry>,
    probe: Rc<dyn ProcessProbe>,
    /// The field the last press/focus aimed at: Background `type` goes here
    /// when the target's window is inactive and the toolkit reports no focus.
    bg_field: Rc<std::cell::RefCell<Option<Obj>>>,
}

impl Shared {
    /// The target's application object. Every registry entry's pid is
    /// looked up; only the match is kept, nothing else is read or logged.
    fn app(&self, target: TargetBinding) -> Result<Obj, String> {
        let registry = Obj { name: bus::REGISTRY.into(), path: bus::ROOT_PATH.into() };
        let refs = bus::accessible(&self.conn, &registry)?
            .get_children()
            .map_err(|e| format!("at-spi: registry: {e}"))?;
        let apps: Vec<Obj> = refs.iter().filter_map(Obj::from_ref).collect();
        let pids: Vec<(String, u32)> =
            apps.iter().filter_map(|a| bus::pid_of(&self.conn, &a.name).map(|p| (a.name.clone(), p))).collect();
        let name = tree::filter_apps(&pids, target, self.probe.as_ref())
            .ok_or("no_target_app: the target exposes no accessibility tree (restart it with accessibility on)")?;
        apps.into_iter().find(|a| a.name == name).ok_or_else(|| "no_target_app".to_string())
    }

    fn walk(&self, target: TargetBinding, caps: Caps) -> Result<Walked3, String> {
        let app = self.app(target)?;
        let walk = tree::walk(&mut DbusSource { conn: &self.conn, root: app.clone() }, app.clone(), caps);
        let places = tree::place_toplevels(&walk, &self.geom.target_windows(target));
        Ok((app, walk, places))
    }

    pub(crate) fn tree(&self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        let (_, walk, places) = self.walk(target, CAPS)?;
        let rects = tree::frame_rects(&walk, &places, region, frame);
        Ok(tree::build(&walk, &rects).iter().map(|a| to_ax(a, target)).collect())
    }

    /// `Action.DoAction` with the preferred action.
    fn press(&self, o: &Obj) -> Result<&'static str, String> {
        let action = bus::action(&self.conn, o)?;
        let names: Vec<String> = action.get_actions().map_err(|e| format!("at-spi: GetActions: {e}"))?.into_iter().map(|a| a.name).collect();
        if names.is_empty() {
            return Err("bad_command: element has no action".into());
        }
        match action.do_action(act::pick_action(&names) as i32) {
            Ok(true) => Ok("ax-press"),
            Ok(false) => Err("bad_command: the element refused the action".into()),
            Err(e) => Err(format!("at-spi: DoAction: {e}")),
        }
    }

    fn has_action(&self, o: &Obj) -> bool {
        bus::action(&self.conn, o).ok().and_then(|a| a.n_actions().ok()).is_some_and(|n| n > 0)
    }

    fn is_focused(&self, o: &Obj) -> bool {
        bus::accessible(&self.conn, o).ok().and_then(|a| a.get_state().ok()).is_some_and(|s| s.contains(State::Focused))
    }

    fn is_editable(&self, o: &Obj) -> bool {
        bus::accessible(&self.conn, o).ok().and_then(|a| a.get_interfaces().ok()).is_some_and(|i| i.contains(Interface::EditableText))
    }

    fn focus(&self, o: &Obj) -> Result<&'static str, String> {
        let granted = match bus::component(&self.conn, o)?.grab_focus() {
            Ok(g) => g,
            Err(e) => return Err(format!("at-spi: GrabFocus: {e}")),
        };
        // Qt refuses focus in an inactive window (Background mode's normal
        // case) and answers false for a widget that already has it.
        let editable = self.is_editable(o);
        let remember = act::focus_outcome(granted, !granted && self.is_focused(o), editable)?;
        *self.bg_field.borrow_mut() = remember.then(|| o.clone());
        Ok("ax-focus")
    }

    /// Insert text; `force_caret` always inserts at the caret (Background typing).
    fn insert(&self, o: &Obj, raw: &RawNode<Obj>, text: &str, force_caret: bool) -> Result<&'static str, String> {
        let t = if raw.has_text { bus::text(&self.conn, o).ok() } else { None };
        let count = t.as_ref().and_then(|t| t.character_count().ok()).unwrap_or(0);
        let mut how = act::insert_via(raw.protected(), raw.editable, count)?;
        if force_caret {
            how = InsertVia::InsertAtCaret;
        }
        let edit = bus::editable_text(&self.conn, o)?;
        if !raw.focused {
            let _ = bus::component(&self.conn, o).and_then(|c| c.grab_focus().map_err(|e| e.to_string()));
        }
        let ok = match how {
            InsertVia::SetContents => edit.set_text_contents(text),
            InsertVia::InsertAtCaret => {
                let caret = t.as_ref().and_then(|t| t.caret_offset().ok()).filter(|c| *c >= 0).unwrap_or(count);
                edit.insert_text(caret, text, text.chars().count() as i32)
            }
        };
        match ok {
            Ok(true) => Ok(act::via(how)),
            Ok(false) => Err("bad_command: the element refused the text".into()),
            Err(e) => Err(format!("at-spi: EditableText: {e}")),
        }
    }

    pub(crate) fn act(&self, target: TargetBinding, map: ([f64; 4], [u32; 2]), el: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        let (_, walk, places) = self.walk(target, CAPS)?;
        let rects = tree::frame_rects(&walk, &places, map.0, map.1);
        let i = tree::find_element(&walk, &rects, el, target).ok_or("stale_target")?;
        let n = &walk.nodes[i];
        match action {
            AxAction::Press => match act::press_kind(&n.raw.role_name, n.raw.editable, self.has_action(&n.id)) {
                Some(ClickKind::Focus) => self.focus(&n.id),
                Some(ClickKind::Press) => self.press(&n.id),
                None => Err("bad_command: element has no action".into()),
            },
            AxAction::Focus => self.focus(&n.id),
            AxAction::Insert(text) => self.insert(&n.id, &n.raw, text, false),
        }
    }

    /// Background click: the deepest target element at a global point, or
    /// its nearest ancestor with an action, is pressed.
    pub(crate) fn press_at(&self, target: TargetBinding, p: [f64; 2]) -> Result<&'static str, String> {
        let frames = self.geom.target_windows(target);
        let frame = frames.iter().copied().find(|f| coords::contains(*f, p)).ok_or("off_target_window")?;
        // Toplevels only: depth 1.
        let (app, walk, places) = self.walk(target, Caps { max_depth: 1, ..CAPS })?;
        let (top, place) = walk
            .nodes
            .iter()
            .zip(&places)
            .find_map(|(n, pl)| pl.filter(|pl| pl.origin == [frame[0], frame[1]]).map(|pl| (n.id.clone(), pl)))
            .ok_or("off_target_window")?;
        let [x, y] = coords::to_window(p, place.origin, place.deco);
        let mut cur = top.clone();
        for _ in 0..MAX_STEPS {
            let next = bus::component(&self.conn, &cur)
                .ok()
                .and_then(|c| c.get_accessible_at_point(x, y, CoordType::Window).ok())
                .and_then(|r| Obj::from_ref(&r));
            match next {
                Some(n) if n != cur && n.name == app.name => cur = n,
                _ => break,
            }
        }
        // Climb to the first control or field, never above the toplevel.
        for _ in 0..MAX_STEPS {
            let acc = bus::accessible(&self.conn, &cur).ok();
            let role_name = acc.as_ref().and_then(|a| a.get_role_name().ok()).unwrap_or_default();
            let editable = acc
                .as_ref()
                .and_then(|a| a.get_interfaces().ok())
                .is_some_and(|i| i.contains(Interface::EditableText));
            match act::click_kind(&role_name, editable) {
                Some(ClickKind::Press) if self.has_action(&cur) => return self.press(&cur),
                Some(ClickKind::Focus) => return self.focus(&cur),
                _ => {}
            }
            if cur == top {
                break;
            }
            match acc.and_then(|a| a.parent().ok()).and_then(|r| Obj::from_ref(&r)) {
                Some(parent) if parent.name == app.name && parent != app => cur = parent,
                _ => break,
            }
        }
        Err("off_target_element".into())
    }

    /// Is one of the target's toplevel windows the active window?
    pub(crate) fn target_active(&self, target: TargetBinding) -> Result<bool, String> {
        let app = self.app(target)?;
        let tops = bus::accessible(&self.conn, &app)?.get_children().map_err(|e| format!("at-spi: children: {e}"))?;
        Ok(tops.iter().filter_map(Obj::from_ref).any(|t| {
            bus::accessible(&self.conn, &t).ok().and_then(|a| a.get_state().ok()).is_some_and(|s| s.contains(State::Active))
        }))
    }

    /// The focus widget: the deepest focused node (toolkits mark its
    /// ancestors focused too).
    fn focused(&self, target: TargetBinding) -> Option<(Obj, RawNode<Obj>)> {
        let (_, walk, _) = self.walk(target, CAPS).ok()?;
        let i = tree::focused(&walk, |_| true)?;
        let n = walk.nodes.into_iter().nth(i)?;
        Some((n.id, n.raw))
    }

    pub(crate) fn insert_focused(&self, target: TargetBinding, text: &str) -> Result<&'static str, String> {
        let app = self.app(target)?;
        let focused = self.focused(target).filter(|(_, raw)| raw.editable || raw.protected());
        // Only a field of the target's own application (same bus name): never
        // one remembered from an app that is no longer the target.
        let remembered = self.bg_field.borrow().clone().filter(|o| o.name == app.name).and_then(|o| {
            let raw = DbusSource { conn: &self.conn, root: o.clone() }.node(&o)?;
            (raw.editable || raw.protected()).then_some((o, raw))
        });
        let (o, raw) = match act::type_into(focused.is_some(), remembered.is_some()) {
            Some(act::TypeInto::Focused) => focused,
            Some(act::TypeInto::Remembered) => remembered,
            None => None,
        }
        .ok_or("bad_command: no focused field in the target")?;
        // Protected text is refused here, by role.
        self.insert(&o, &raw, text, true)
    }

    pub(crate) fn return_focused(&self, target: TargetBinding) -> Result<&'static str, String> {
        self.app(target)?;
        match self.focused(target) {
            Some((o, raw)) if raw.actionable && self.has_action(&o) => self.press(&o),
            _ => Err("bad_command: key return needs drive mode on Linux (the focused element has no action)".into()),
        }
    }
}

/// Whether the bound target's window is active (AT-SPI STATE_ACTIVE).
pub struct AtspiFront {
    shared: Shared,
}

impl AtspiFront {
    pub fn is_active(&self, target: TargetBinding) -> Result<bool, String> {
        self.shared.target_active(target)
    }
}

/// AT-SPI `Accessibility` for the bound target.
pub struct AtspiBackend {
    shared: Shared,
    /// The mapping of the last `tree()` call; `act()` locates elements with it.
    last_map: Option<([f64; 4], [u32; 2])>,
}

/// Connect to the a11y bus. Fails with a clear message when accessibility is
/// off (`enable_a11y` turns it on).
pub fn connect(geom: Box<dyn WindowGeometry>, probe: Box<dyn ProcessProbe>) -> Result<AtspiBackend, String> {
    let conn = bus::open()?;
    Ok(AtspiBackend { shared: Shared { conn, geom: Rc::from(geom), probe: Rc::from(probe), bg_field: Default::default() }, last_map: None })
}

impl AtspiBackend {
    /// Debug aid for probes: the target's raw walk, one line per node (depth,
    /// role, name, `GetExtents(WINDOW)`, focus, object path). Target only.
    pub fn dump(&self, target: TargetBinding) -> Result<Vec<String>, String> {
        let (_, walk, places) = self.shared.walk(target, CAPS)?;
        Ok(walk
            .nodes
            .iter()
            .zip(&places)
            .map(|(n, p)| {
                format!(
                    "{}{} {:?} ext={:?} [{}{}{}{}]{} {}",
                    "  ".repeat(n.depth),
                    n.raw.role_name,
                    n.raw.name,
                    n.raw.extents,
                    if n.raw.has_text { "T" } else { "" },
                    if n.raw.editable { "E" } else { "" },
                    if n.raw.actionable { "A" } else { "" },
                    if n.raw.focused { "F" } else { "" },
                    p.map(|p| format!(" placed={:?}+{:?}", p.origin, p.deco)).unwrap_or_default(),
                    n.id.path
                )
            })
            .collect())
    }

    /// The Background-mode poster on the same connection.
    pub fn background(&self) -> AtspiBackground {
        AtspiBackground { shared: self.shared.clone() }
    }

    /// Drive mode's "is the target in front" check on the same connection.
    pub fn front(&self) -> AtspiFront {
        AtspiFront { shared: self.shared.clone() }
    }
}

impl Accessibility for AtspiBackend {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.last_map = Some((region, frame));
        self.shared.tree(target, region, frame)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        let map = self.last_map.ok_or("no_frame_mapping")?;
        self.shared.act(target, map, element, action)
    }
}
