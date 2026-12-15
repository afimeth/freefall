//! The target application only, walked with caps. Pure: the live backend
//! implements [`Source`] over D-Bus; tests implement it over synthetic trees.

use std::collections::{HashSet, VecDeque};
use std::hash::Hash;
use std::time::{Duration, Instant};

use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::AxElement;

use super::{Accessible, coords, role, to_ax};

/// Registry applications as `(bus name, connection pid)` to the bus name of
/// the bound target: the pid must match and the process must still be the
/// same instance (its /proc start time matches), so a reused pid never
/// passes. Every other entry is dropped unread.
pub fn filter_apps(apps: &[(String, u32)], target: TargetBinding, probe: &dyn ProcessProbe) -> Option<String> {
    apps.iter()
        .find(|(_, pid)| *pid == target.pid && probe.start_time(*pid) == Some(target.start_time))
        .map(|(name, _)| name.clone())
}

#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub budget: Duration,
}

/// 4000 nodes, depth 40, 1.5 s.
pub const CAPS: Caps = Caps { max_nodes: 4000, max_depth: 40, budget: Duration::from_millis(1500) };

/// One accessible as the source reads it, before its text.
#[derive(Debug, Clone)]
pub struct RawNode<Id> {
    pub role_name: String,
    pub name: String,
    pub description: String,
    /// STATE_ENABLED or STATE_SENSITIVE.
    pub enabled: bool,
    /// STATE_SHOWING. A node without it is skipped with its subtree.
    pub showing: bool,
    /// STATE_FOCUSED.
    pub focused: bool,
    /// Implements Text (read only for unprotected nodes).
    pub has_text: bool,
    /// Implements EditableText.
    pub editable: bool,
    /// Implements Action.
    pub actionable: bool,
    /// `GetExtents(WINDOW)`: relative to its toplevel's client area.
    pub extents: Option<[i64; 4]>,
    pub children: Vec<Id>,
}

impl<Id> Default for RawNode<Id> {
    fn default() -> Self {
        RawNode {
            role_name: String::new(),
            name: String::new(),
            description: String::new(),
            enabled: false,
            showing: false,
            focused: false,
            has_text: false,
            editable: false,
            actionable: false,
            extents: None,
            children: Vec::new(),
        }
    }
}

impl<Id> RawNode<Id> {
    pub fn protected(&self) -> bool {
        role(&self.role_name).1
    }
}

pub trait Source {
    type Id: Clone + Eq + Hash;
    /// Read one node; None when it vanished or failed.
    fn node(&mut self, id: &Self::Id) -> Option<RawNode<Self::Id>>;
    /// Its Text contents. Never called for protected text.
    fn text(&mut self, id: &Self::Id) -> Option<String>;
    /// Read several nodes (a live source pipelines the calls).
    fn nodes(&mut self, ids: &[Self::Id]) -> Vec<Option<RawNode<Self::Id>>> {
        ids.iter().map(|i| self.node(i)).collect()
    }
    /// Text of several nodes, none of them protected.
    fn texts(&mut self, ids: &[Self::Id]) -> Vec<Option<String>> {
        ids.iter().map(|i| self.text(i)).collect()
    }
}

/// Nodes read per batch; the caps are checked between batches.
const BATCH: usize = 48;

#[derive(Debug, Clone)]
pub struct Walked<Id> {
    pub id: Id,
    pub parent: Option<usize>,
    pub depth: usize,
    /// Index of the depth-1 ancestor (the toplevel window), itself included.
    pub top: Option<usize>,
    pub raw: RawNode<Id>,
    pub text: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Walk<Id> {
    /// Breadth-first order; index 0 is the application root.
    pub nodes: Vec<Walked<Id>>,
    /// A cap stopped the walk early.
    pub truncated: bool,
}

/// Breadth-first from the application root, within `caps`. The root (depth 0)
/// is kept whatever its states; below it, non-SHOWING nodes are skipped with
/// their subtrees, protected text is kept (so it can be refused by role) but
/// its text is never read and its children are never visited.
pub fn walk<S: Source>(src: &mut S, root: S::Id, caps: Caps) -> Walk<S::Id> {
    let deadline = Instant::now() + caps.budget;
    let mut nodes: Vec<Walked<S::Id>> = Vec::new();
    let mut seen: HashSet<S::Id> = HashSet::new();
    let mut queue: VecDeque<(S::Id, Option<usize>, usize)> = VecDeque::from([(root, None, 0)]);
    let mut truncated = false;
    while !queue.is_empty() {
        if nodes.len() >= caps.max_nodes || Instant::now() >= deadline {
            truncated = true;
            break;
        }
        // The next nodes in breadth-first order, read together.
        let room = BATCH.min(caps.max_nodes - nodes.len());
        let mut batch = Vec::new();
        while batch.len() < room {
            let Some((id, parent, depth)) = queue.pop_front() else { break };
            if depth > caps.max_depth {
                truncated = true;
                continue;
            }
            if !seen.insert(id.clone()) {
                continue; // a cycle in a broken tree
            }
            batch.push((id, parent, depth));
        }
        let ids: Vec<S::Id> = batch.iter().map(|b| b.0.clone()).collect();
        let kept: Vec<_> = batch
            .into_iter()
            .zip(src.nodes(&ids))
            .filter_map(|(b, raw)| raw.filter(|r| b.2 == 0 || r.showing).map(|r| (b, r)))
            .collect();
        let text_ids: Vec<S::Id> = kept.iter().filter(|(_, r)| r.has_text && !r.protected()).map(|(b, _)| b.0.clone()).collect();
        let mut texts = src.texts(&text_ids).into_iter();
        for ((id, parent, depth), mut raw) in kept {
            let protected = raw.protected();
            let text = if raw.has_text && !protected { texts.next().flatten() } else { None };
            let children = if protected { Vec::new() } else { std::mem::take(&mut raw.children) };
            let me = nodes.len();
            let top = match depth {
                0 => None,
                1 => Some(me),
                _ => parent.and_then(|p| nodes[p].top),
            };
            nodes.push(Walked { id, parent, depth, top, raw, text });
            for c in children {
                queue.push_back((c, Some(me), depth + 1));
            }
        }
    }
    Walk { nodes, truncated }
}

/// Where a toplevel sits: its window's global origin and decoration offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub origin: [f64; 2],
    pub deco: [f64; 2],
}

/// Match each toplevel (depth 1) to a KWin frame rect by size; toplevels
/// with no frame (hidden or popups KWin did not list) get None.
pub fn place_toplevels<Id>(walk: &Walk<Id>, frames: &[[f64; 4]]) -> Vec<Option<Placement>> {
    let mut taken = Vec::new();
    let mut out = vec![None; walk.nodes.len()];
    for (i, n) in walk.nodes.iter().enumerate().filter(|(_, n)| n.depth == 1) {
        let Some(e) = n.raw.extents else { continue };
        let client = [e[2] as f64, e[3] as f64];
        if let Some(f) = coords::match_window(client, frames, &taken) {
            taken.push(f);
            let fr = frames[f];
            out[i] = Some(Placement { origin: [fr[0], fr[1]], deco: coords::decoration([fr[2], fr[3]], client) });
        }
    }
    out
}

/// Each node's rect in frame pixels, or `OFF_FRAME` when its toplevel has no
/// window, or it has no extents or a zero size.
pub fn frame_rects<Id>(walk: &Walk<Id>, placements: &[Option<Placement>], region: [f64; 4], frame: [u32; 2]) -> Vec<[i64; 4]> {
    walk.nodes
        .iter()
        .map(|n| {
            let place = n.top.and_then(|t| placements[t]);
            match (place, n.raw.extents) {
                // A zero-size element (collapsed, or an empty toolbar slot) can't be seen or hit.
                (Some(p), Some(e)) if e[2] > 0 && e[3] > 0 => coords::to_frame_px(e, p.origin, p.deco, region, frame),
                _ => coords::OFF_FRAME,
            }
        })
        .collect()
}

fn accessible<Id>(n: &Walked<Id>, rect: [i64; 4]) -> Accessible {
    Accessible {
        role_name: n.raw.role_name.clone(),
        name: n.raw.name.clone(),
        description: n.raw.description.clone(),
        text: n.text.clone(),
        enabled: n.raw.enabled,
        rect,
        children: Vec::new(),
    }
}

/// The walk as `Accessible` trees, one per toplevel (the application root
/// itself is not a window and is left out).
pub fn build<Id>(walk: &Walk<Id>, rects: &[[i64; 4]]) -> Vec<Accessible> {
    let n = walk.nodes.len();
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, w) in walk.nodes.iter().enumerate() {
        // The toplevels are the roots: the application node keeps none.
        if let Some(p) = w.parent.filter(|_| w.depth > 1) {
            kids[p].push(i);
        }
    }
    // Children always come after their parent in BFS order: build bottom-up.
    let mut built: Vec<Option<Accessible>> = (0..n).map(|_| None).collect();
    for i in (0..n).rev() {
        let mut a = accessible(&walk.nodes[i], rects[i]);
        a.children = kids[i].iter().filter_map(|&c| built[c].take()).collect();
        built[i] = Some(a);
    }
    walk.nodes
        .iter()
        .enumerate()
        .filter(|(_, w)| w.depth == 1)
        .filter_map(|(i, _)| built[i].take())
        .collect()
}

/// The walked node a core `AxElement` refers to: same normalized role, title
/// and label, rect within 1 px. Protected nodes never match.
pub fn find_element<Id>(walk: &Walk<Id>, rects: &[[i64; 4]], el: &AxElement, app: TargetBinding) -> Option<usize> {
    walk.nodes.iter().enumerate().position(|(i, n)| {
        let ax = to_ax(&accessible(n, rects[i]), app);
        let r = ax.rect;
        !ax.secure
            && ax.role == el.role
            && ax.title == el.title
            && ax.label == el.label
            && (r[0] - el.x).abs() <= 1
            && (r[1] - el.y).abs() <= 1
            && (r[2] - el.w).abs() <= 1
            && (r[3] - el.h).abs() <= 1
    })
}

/// The focused node: toolkits mark ancestors of the focus widget too, so
/// the deepest focused node that passes `want` wins.
pub fn focused<Id>(walk: &Walk<Id>, want: impl Fn(&RawNode<Id>) -> bool) -> Option<usize> {
    walk.nodes.iter().rposition(|n| n.raw.focused && n.depth > 0 && want(&n.raw))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::cell::RefCell;

    /// A synthetic tree: id -> node.
    #[derive(Default)]
    pub struct Fake {
        pub nodes: HashMap<u32, RawNode<u32>>,
        pub texts: HashMap<u32, String>,
        pub text_reads: Rc<RefCell<Vec<u32>>>,
    }

    impl Source for Fake {
        type Id = u32;
        fn node(&mut self, id: &u32) -> Option<RawNode<u32>> {
            self.nodes.get(id).cloned()
        }
        fn text(&mut self, id: &u32) -> Option<String> {
            self.text_reads.borrow_mut().push(*id);
            self.texts.get(id).cloned()
        }
    }

    pub fn node(role: &str, name: &str, extents: [i64; 4], children: Vec<u32>) -> RawNode<u32> {
        RawNode {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            showing: true,
            extents: Some(extents),
            children,
            ..Default::default()
        }
    }

    struct Probe(HashMap<u32, u64>);
    impl ProcessProbe for Probe {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
    }

    #[test]
    fn filter_apps_keeps_only_the_bound_instance() {
        let target = TargetBinding { pid: 42, start_time: 1000 };
        let apps = vec![(":1.5".to_string(), 7), (":1.9".to_string(), 42), (":1.12".to_string(), 99)];
        let alive = Probe(HashMap::from([(7, 1), (42, 1000), (99, 3)]));
        assert_eq!(filter_apps(&apps, target, &alive).as_deref(), Some(":1.9"));
        // Pid 42 was reused by another process: its start time differs.
        let reused = Probe(HashMap::from([(7, 1), (42, 2222)]));
        assert_eq!(filter_apps(&apps, target, &reused), None);
        // The target exited.
        assert_eq!(filter_apps(&apps, target, &Probe(HashMap::new())), None);
        // No app for that pid.
        assert_eq!(filter_apps(&apps[..1], target, &alive), None);
    }

    fn app_with_window(win_children: Vec<u32>) -> Fake {
        let mut f = Fake::default();
        f.nodes.insert(0, RawNode { role_name: "application".into(), showing: false, children: vec![1], ..Default::default() });
        f.nodes.insert(1, node("frame", "Win", [0, 0, 800, 600], win_children));
        f
    }

    #[test]
    fn walk_caps_a_wide_tree_at_the_node_limit() {
        let kids: Vec<u32> = (10..10_010).collect();
        let mut f = app_with_window(kids.clone());
        for k in kids {
            f.nodes.insert(k, node("push button", "b", [0, 0, 10, 10], vec![]));
        }
        let w = walk(&mut f, 0, Caps { max_nodes: 4000, ..CAPS });
        assert_eq!(w.nodes.len(), 4000);
        assert!(w.truncated);
        assert_eq!(w.nodes[0].depth, 0);
        assert!(w.nodes[2..].iter().all(|n| n.depth == 2 && n.top == Some(1)));
    }

    #[test]
    fn walk_caps_a_deep_tree_at_the_depth_limit() {
        let mut f = app_with_window(vec![2]);
        for d in 2..200u32 {
            f.nodes.insert(d, node("filler", "", [0, 0, 1, 1], vec![d + 1]));
        }
        let w = walk(&mut f, 0, CAPS);
        assert_eq!(w.nodes.iter().map(|n| n.depth).max(), Some(40));
        assert_eq!(w.nodes.len(), 41);
        assert!(w.truncated);
        // A cycle is visited once.
        let mut c = app_with_window(vec![2]);
        c.nodes.insert(2, node("filler", "", [0, 0, 1, 1], vec![1, 2]));
        let w = walk(&mut c, 0, CAPS);
        assert_eq!(w.nodes.len(), 3);
        assert!(!w.truncated);
    }

    #[test]
    fn walk_stops_at_the_deadline() {
        let mut f = app_with_window(vec![]);
        let w = walk(&mut f, 0, Caps { budget: Duration::ZERO, ..CAPS });
        assert!(w.nodes.is_empty() && w.truncated);
    }

    #[test]
    fn walk_skips_hidden_subtrees_and_never_reads_protected_text() {
        let mut f = app_with_window(vec![2, 3, 4]);
        let mut hidden = node("menu", "File", [0, 0, 10, 10], vec![5]);
        hidden.showing = false;
        f.nodes.insert(2, hidden);
        f.nodes.insert(5, node("menu item", "Quit", [0, 0, 10, 10], vec![]));
        let mut pw = node("password text", "Password", [0, 30, 100, 20], vec![6]);
        pw.has_text = true;
        f.nodes.insert(3, pw);
        f.nodes.insert(6, node("label", "inside", [0, 0, 1, 1], vec![]));
        let mut entry = node("entry", "User", [0, 0, 100, 20], vec![]);
        entry.has_text = true;
        f.nodes.insert(4, entry);
        f.texts.insert(3, "secret".into());
        f.texts.insert(4, "dondi".into());
        let reads = f.text_reads.clone();
        let w = walk(&mut f, 0, CAPS);
        let ids: Vec<u32> = w.nodes.iter().map(|n| n.id).collect();
        assert_eq!(ids, [0, 1, 3, 4]);
        assert_eq!(*reads.borrow(), [4]);
        assert!(w.nodes[2].text.is_none());
        assert_eq!(w.nodes[3].text.as_deref(), Some("dondi"));
    }

    #[test]
    fn walk_builds_trees_with_frame_rects_and_finds_elements() {
        let mut f = app_with_window(vec![2, 3]);
        f.nodes.insert(2, node("push button", "OK", [10, 20, 80, 24], vec![4]));
        f.nodes.insert(4, node("push button", "Hidden", [600, 6, 0, 0], vec![]));
        let mut field = node("text", "Doc", [0, 50, 800, 550], vec![]);
        field.focused = true;
        field.editable = true;
        f.nodes.insert(3, field);
        let w = walk(&mut f, 0, CAPS);
        // KWin frame: 802x631 at (100, 50) -> decoration (1, 30).
        let places = place_toplevels(&w, &[[100.0, 50.0, 802.0, 631.0]]);
        assert_eq!(places[1], Some(Placement { origin: [100.0, 50.0], deco: [1.0, 30.0] }));
        let rects = frame_rects(&w, &places, [0.0, 0.0, 1280.0, 800.0], [1280, 800]);
        assert_eq!(rects[0], coords::OFF_FRAME);
        assert_eq!(rects[2], [111, 100, 80, 24]);
        assert_eq!(rects[4], coords::OFF_FRAME);
        let roots = build(&w, &rects);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].children.len(), 2);
        assert_eq!(roots[0].children[0].children[0].name, "Hidden");
        assert_eq!(roots[0].children[0].name, "OK");
        let app = TargetBinding { pid: 1, start_time: 2 };
        let el = AxElement {
            n: Some(1), role: "button".into(), title: Some("OK".into()), label: None, placeholder: None, id: None,
            value: None, enabled: None, x: 112, y: 99, w: 80, h: 25,
        };
        assert_eq!(find_element(&w, &rects, &el, app), Some(2));
        let moved = AxElement { x: 115, ..el.clone() };
        assert_eq!(find_element(&w, &rects, &moved, app), None);
        assert_eq!(focused(&w, |_| true), Some(3));
        assert_eq!(focused(&w, |r| r.actionable), None);
        // Without a matching window, rects are off the frame.
        let none = place_toplevels(&w, &[[0.0, 0.0, 100.0, 100.0]]);
        assert!(frame_rects(&w, &none, [0.0, 0.0, 1280.0, 800.0], [1280, 800]).iter().all(|r| *r == coords::OFF_FRAME));
    }
}
