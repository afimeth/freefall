//! Android accessibility: uiautomator nodes to core [`AxNode`]s and element
//! actions through the safe input entry points.
//!
//! Rects are converted from device pixels to frame pixels using
//! `frame / region`. Nodes from other packages are dropped (except
//! `com.android.systemui` status/navigation bars), password nodes are marked
//! secure and never expose their text or subtree.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, TargetBinding};
use freefall_client_core::protocol::AxElement;

use crate::device::{CachedTree, Device, UiNode};
use crate::input;
use crate::uitree;

/// The minimum interval between a tap that focuses a field and its text.
const INSERT_FOCUS_WAIT: Duration = Duration::from_millis(150);

/// Android accessibility backend for one device.
pub struct AndroidAx {
    dev: Arc<Device>,
    wait: Duration,
    scale_wait: bool,
}

impl AndroidAx {
    /// New backend using the design wait for a matching cached tree, scaled to
    /// the measured uiautomator dump time on this device.
    pub fn new(dev: Arc<Device>) -> Self {
        AndroidAx {
            dev,
            wait: uitree::TREE_WAIT,
            scale_wait: true,
        }
    }

    /// New backend with an explicit tree wait (tests use a short one).
    pub fn with_wait(dev: Arc<Device>, wait: Duration) -> Self {
        AndroidAx {
            dev,
            wait,
            scale_wait: false,
        }
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.dev
    }

    fn tree_wait(&self) -> Duration {
        if !self.scale_wait {
            return self.wait;
        }
        match self.dev.shared().last_dump {
            Some(measured) => self.wait.max(measured + measured / 2 + Duration::from_millis(500)),
            None => self.wait,
        }
    }
}

/// The front package from a uiautomator focus string `pkg/activity`.
pub fn focus_package(focus: &str) -> &str {
    focus.split_once('/').map(|(pkg, _)| pkg).unwrap_or(focus)
}

/// Whether a node's package may be listed for the given front package.
pub fn package_allowed(package: &str, focus_pkg: &str) -> bool {
    package == focus_pkg || package == "com.android.systemui"
}

fn simple_class(class: &str) -> &str {
    class.rsplit('.').next().unwrap_or(class)
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Whether a node is an editable text field.
pub fn is_editable(node: &UiNode) -> bool {
    let simple = simple_class(&node.class);
    node.editable || simple.ends_with("EditText") || simple.ends_with("AutoCompleteTextView")
}

/// Map a uiautomator class/attributes to a normalized core role.
pub fn role_for(node: &UiNode, parent_class: Option<&str>) -> &'static str {
    let simple = simple_class(&node.class);
    let parent_simple = parent_class.map(simple_class);
    if is_editable(node) {
        return "field";
    }
    if simple.ends_with("RadioButton") {
        return "radio";
    }
    if matches!(simple, "CheckBox" | "Switch" | "ToggleButton") || node.checkable {
        return "checkbox";
    }
    if simple.ends_with("Spinner") {
        return "combobox";
    }
    if simple.ends_with("SeekBar") {
        return "slider";
    }
    if simple.contains("TabView")
        || simple.contains("TabWidget")
        || simple.ends_with("Tab")
        || parent_simple == Some("TabWidget")
    {
        return "tab";
    }
    if simple.ends_with("Button") {
        return "button";
    }
    if node.clickable
        && matches!(
            parent_simple,
            Some("RecyclerView" | "ListView" | "GridView")
        )
    {
        return "row";
    }
    if simple == "TextView" {
        return "text";
    }
    if simple == "ImageView" {
        return if node.clickable { "button" } else { "image" };
    }
    if node.clickable {
        return "button";
    }
    "group"
}

fn descendant_text(node: &UiNode, ctx: &MapCtx<'_>) -> Option<String> {
    fn collect(node: &UiNode, ctx: &MapCtx<'_>, out: &mut Vec<String>) {
        for child in &node.children {
            if out.len() >= 2 {
                return;
            }
            // Password subtrees are secure, and another app's nodes are not
            // this app's visible text.
            if child.password || !package_allowed(&child.package, ctx.focus_pkg) {
                continue;
            }
            if let Some(t) = non_empty(&child.text) {
                out.push(t);
            }
            collect(child, ctx, out);
        }
    }
    let mut texts = Vec::new();
    collect(node, ctx, &mut texts);
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(" · "))
    }
}

fn id_for(res_id: &str) -> Option<String> {
    let trimmed = res_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let id = trimmed
        .rsplit_once(":id/")
        .map(|(_, id)| id)
        .unwrap_or(trimmed);
    non_empty(id)
}

fn title_for(node: &UiNode, role: &str, ctx: &MapCtx<'_>) -> Option<String> {
    if role == "row" {
        return descendant_text(node, ctx).or_else(|| non_empty(&node.text));
    }
    if role == "button" {
        return non_empty(&node.text).or_else(|| descendant_text(node, ctx));
    }
    non_empty(&node.text)
}

/// Map device-pixel bounds to `[x, y, w, h]` in frame pixels.
pub fn map_bounds(bounds: [i32; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let sx = if region[2] > 0.0 {
        frame[0] as f64 / region[2]
    } else {
        1.0
    };
    let sy = if region[3] > 0.0 {
        frame[1] as f64 / region[3]
    } else {
        1.0
    };
    let x1 = ((bounds[0] as f64 - region[0]) * sx).round() as i64;
    let y1 = ((bounds[1] as f64 - region[1]) * sy).round() as i64;
    let x2 = ((bounds[2] as f64 - region[0]) * sx).round() as i64;
    let y2 = ((bounds[3] as f64 - region[1]) * sy).round() as i64;
    [x1, y1, (x2 - x1).max(0), (y2 - y1).max(0)]
}

/// One mapping context: front package, owner binding and frame geometry.
#[derive(Clone, Copy)]
struct MapCtx<'a> {
    focus_pkg: &'a str,
    binding: TargetBinding,
    region: [f64; 4],
    frame: [u32; 2],
}

fn own_node(node: &UiNode, parent_class: Option<&str>, ctx: &MapCtx<'_>) -> AxNode {
    let role = role_for(node, parent_class);
    let editable = is_editable(node);
    let value = if editable && !node.password {
        non_empty(&node.text)
    } else {
        None
    };
    AxNode {
        role: role.to_string(),
        title: if node.password {
            None
        } else {
            title_for(node, role, ctx)
        },
        label: non_empty(&node.desc),
        placeholder: if editable {
            non_empty(&node.hint)
        } else {
            None
        },
        id: id_for(&node.res_id),
        value,
        enabled: node.enabled,
        secure: node.password,
        owner: Some(ctx.binding),
        rect: map_bounds(node.bounds, ctx.region, ctx.frame),
        children: Vec::new(),
    }
}

fn map_node(node: &UiNode, parent_class: Option<&str>, ctx: &MapCtx<'_>) -> Option<AxNode> {
    if !package_allowed(&node.package, ctx.focus_pkg) {
        return None;
    }
    let mut ax = own_node(node, parent_class, ctx);
    if !node.password {
        ax.children = node
            .children
            .iter()
            .filter_map(|child| map_node(child, Some(&node.class), ctx))
            .collect();
    }
    Some(ax)
}

/// Map a parsed uiautomator forest to core accessibility nodes.
pub fn map_roots(
    roots: &[UiNode],
    binding: TargetBinding,
    focus: &str,
    region: [f64; 4],
    frame: [u32; 2],
) -> Vec<AxNode> {
    let ctx = MapCtx {
        focus_pkg: focus_package(focus),
        binding,
        region,
        frame,
    };
    roots
        .iter()
        .filter_map(|root| map_node(root, None, &ctx))
        .collect()
}

fn rect_matches(ax: &AxNode, element: &AxElement) -> bool {
    (ax.rect[0] - element.x).abs() <= 2
        && (ax.rect[1] - element.y).abs() <= 2
        && (ax.rect[2] - element.w).abs() <= 2
        && (ax.rect[3] - element.h).abs() <= 2
}

fn attrs_match(ax: &AxNode, element: &AxElement) -> bool {
    ax.role == element.role
        && ax.title == element.title
        && ax.label == element.label
        && ax.id == element.id
}

fn find_match_node<'a>(
    node: &'a UiNode,
    parent_class: Option<&str>,
    element: &AxElement,
    ctx: &MapCtx<'_>,
) -> Option<(&'a UiNode, AxNode)> {
    if !package_allowed(&node.package, ctx.focus_pkg) {
        return None;
    }
    let ax = own_node(node, parent_class, ctx);
    if attrs_match(&ax, element) && rect_matches(&ax, element) {
        return Some((node, ax));
    }
    if !node.password {
        for child in &node.children {
            if let Some(found) = find_match_node(child, Some(&node.class), element, ctx) {
                return Some(found);
            }
        }
    }
    None
}

/// Find the node in a fresh parse whose mapped role/title/label/id equal the
/// element and whose frame-pixel rect is within 2 px.
pub fn match_element<'a>(
    roots: &'a [UiNode],
    element: &AxElement,
    focus: &str,
    binding: TargetBinding,
    region: [f64; 4],
    frame: [u32; 2],
) -> Option<(&'a UiNode, AxNode)> {
    let ctx = MapCtx {
        focus_pkg: focus_package(focus),
        binding,
        region,
        frame,
    };
    for root in roots {
        if let Some(found) = find_match_node(root, None, element, &ctx) {
            return Some(found);
        }
    }
    None
}

fn centre(node: &UiNode) -> (i32, i32) {
    let [x1, y1, x2, y2] = node.bounds;
    let cx = ((i64::from(x1) + i64::from(x2)) / 2).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let cy = ((i64::from(y1) + i64::from(y2)) / 2).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    (cx as i32, cy as i32)
}

impl Accessibility for AndroidAx {
    fn tree(
        &mut self,
        target: TargetBinding,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Result<Vec<AxNode>, String> {
        if target != self.dev.binding {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + self.tree_wait();
        let mut requested: Option<u64> = None;
        loop {
            let current = uitree::current_fingerprint(&self.dev);
            if let Some((fp, focus)) = current {
                let found = {
                    let shared = self.dev.shared();
                    shared.tree.as_ref().and_then(|tree: &CachedTree| {
                        (tree.fingerprint == fp && tree.focus == focus).then(|| tree.roots.clone())
                    })
                };
                if let Some(roots) = found {
                    return Ok(map_roots(&roots, target, &focus, region, frame));
                }
                if requested != Some(fp) && uitree::request_refresh(&self.dev) {
                    requested = Some(fp);
                }
            }
            if Instant::now() >= deadline {
                return Ok(Vec::new());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn act(
        &mut self,
        target: TargetBinding,
        element: &AxElement,
        action: &AxAction,
    ) -> Result<&'static str, String> {
        if target != self.dev.binding {
            return Err("stale_target".into());
        }
        let roots = uitree::dump_tree(&self.dev)?;
        let (focus, dev_size, frame_size) = {
            let shared = self.dev.shared();
            let dev = shared.frame_map.map(|m| m.dev).unwrap_or(shared.size);
            let frame = shared.frame_map.map(|m| m.frame).unwrap_or(shared.size);
            (shared.focus.clone().unwrap_or_default(), dev, frame)
        };
        let region = [0.0, 0.0, f64::from(dev_size.0), f64::from(dev_size.1)];
        let frame = [frame_size.0, frame_size.1];
        let Some((node, ax)) = match_element(&roots, element, &focus, target, region, frame) else {
            return Err("stale_target".into());
        };
        let (cx, cy) = centre(node);
        match action {
            AxAction::Press => {
                input::safe_tap(&self.dev, cx, cy, Some(node))?;
                Ok("ax-press")
            }
            AxAction::Focus => {
                if !is_editable(node) {
                    return Err("unsupported_on_android".into());
                }
                input::safe_tap(&self.dev, cx, cy, Some(node))?;
                Ok("ax-focus")
            }
            AxAction::Insert(text) => {
                if !is_editable(node) || node.password || ax.secure {
                    return Err("unsupported_on_android".into());
                }
                input::safe_tap(&self.dev, cx, cy, Some(node))?;
                thread::sleep(INSERT_FOCUS_WAIT);
                input::safe_text(&self.dev, text)?;
                Ok("ax-insert")
            }
        }
    }
}
