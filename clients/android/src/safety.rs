//! Safety rules for every Android input path.
//!
//! The checks run in the design's order: policy, keyguard, open deny-list,
//! compose guard, deny labels and the fresh-capture check before every tap or
//! swipe. The first failure is returned as the command error.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::device::{fingerprint, node_at, CachedTree, Device, Thumb, UiNode};
use crate::keys;

/// Default packages whose launch is refused under every policy.
pub const DEFAULT_OPEN_DENY: &[&str] = &[
    "com.android.dialer",
    "com.google.android.dialer",
    "com.samsung.android.dialer",
    "com.android.contacts",
    "com.android.mms",
    "com.google.android.apps.messaging",
    "com.samsung.android.messaging",
    "com.whatsapp",
    "org.telegram.messenger",
    "com.coloros.mms",
    "com.google.android.apps.walletnfcrel",
];

/// Extra compose packages (on top of [`DEFAULT_OPEN_DENY`]).
pub const DEFAULT_COMPOSE_EXTRA: &[&str] =
    &["com.google.android.gm", "com.instagram.android", "com.discord", "com.facebook.orca"];

/// Labels refused for a tap on a node (or its clickable ancestor).
pub const DEFAULT_DENY_LABELS: &[&str] = &[
    "send",
    "gönder",
    "call",
    "ara",
    "buy",
    "satın al",
    "pay",
    "öde",
    "purchase",
    "subscribe",
    "abone ol",
    "install",
    "yükle",
    "sign out",
    "çıkış yap",
    "remove account",
    "hesabı kaldır",
    "delete",
    "sil",
    "reset",
    "sıfırla",
];

pub const STALE_FOCUS: &str = "stale_target: front app changed since the frame";
pub const STALE_TAP: &str = "stale_target: screen changed under the tap point since the frame";
pub const STALE_SWIPE: &str = STALE_TAP;
pub const THUMB_DIFF_LIMIT: f64 = 12.0;
pub const THUMB_WINDOW_CELLS: i64 = 31;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action<'a> {
    Tap { x: i32, y: i32, node: Option<&'a UiNode> },
    Swipe { from: (i32, i32), to: (i32, i32) },
    Key { code: u32 },
    /// A key event with its modifier meta state. Safety checks always test the
    /// base keycode regardless of meta.
    KeyWithMeta { code: u32, meta: u32 },
    Text { len: usize },
    Open { package: &'a str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyKind {
    Observe,
    NavOnly,
    Harmless,
    Playground,
}

fn policy_kind(dev: &Device) -> PolicyKind {
    // Works whether the config keeps the policy as a string or as an enum.
    let s: String = format!("{:?}", dev.cfg.policy)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    match s.as_str() {
        "observe" => PolicyKind::Observe,
        "navonly" => PolicyKind::NavOnly,
        "harmless" => PolicyKind::Harmless,
        "playground" => PolicyKind::Playground,
        _ => PolicyKind::Observe,
    }
}

fn compose_guard_px(dev: &Device) -> i64 {
    dev.cfg.compose_guard_px.to_string().parse::<i64>().unwrap_or(300)
}

fn is_open_denied(dev: &Device, package: &str) -> bool {
    DEFAULT_OPEN_DENY.contains(&package)
        || dev.cfg.extra_compose_packages.iter().any(|p| p == package)
}

fn is_compose_package(dev: &Device, package: &str) -> bool {
    is_open_denied(dev, package)
        || DEFAULT_COMPOSE_EXTRA.contains(&package)
        || dev.cfg.extra_compose_packages.iter().any(|p| p == package)
}

fn shell_window(dev: &Device) -> Result<String, String> {
    dev.adb.shell("dumpsys window", Duration::from_secs(5)).map_err(|_| "keyguard_refused".to_string())
}

fn has_true_token(line: &str, key: &str) -> bool {
    let bytes = line.as_bytes();
    let mut from = 0;
    while let Some(i) = line[from..].find(key) {
        let start = from + i;
        let end = start + key.len();
        let before_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        if before_ok {
            let rest = line[end..].trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let val: String = after_eq
                    .trim_start()
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != ';' && *c != ',')
                    .collect();
                let v = val.trim_end_matches('}').to_ascii_lowercase();
                if v == "true" || v == "1" {
                    return true;
                }
            }
        }
        from = end;
        if from >= line.len() {
            break;
        }
    }
    false
}

/// Parse `dumpsys window` for the keyguard/lock screen flags across Android
/// versions (the fixtures cover 10, 11 and 14). ColorOS/Android 10 only
/// reports `KeyguardServiceDelegate`'s `showing=true`, `mIsShowing=true` and
/// `isStatusBarKeyguard=true`; `showingAndNotOccluded` is true even while
/// unlocked and must not be mistaken for `showing`.
pub fn keyguard_showing(dumpsys_window: &str) -> bool {
    const KEYS: [&str; 6] = [
        "mShowingLockscreen",
        "isKeyguardShowing",
        "mDreamingLockscreen",
        "mKeyguardShowing",
        "isStatusBarKeyguard",
        "mIsShowing",
    ];
    let mut keyguard_block_indent: Option<usize> = None;
    for line in dumpsys_window.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some(block_indent) = keyguard_block_indent
            && indent <= block_indent
        {
            keyguard_block_indent = None;
        }
        if keyguard_block_indent.is_some() && has_true_token(line, "showing") {
            return true;
        }
        if trimmed.starts_with("KeyguardServiceDelegate") {
            if has_true_token(line, "showing") {
                return true;
            }
            keyguard_block_indent = Some(indent);
        }
        for key in KEYS {
            if has_true_token(line, key) {
                return true;
            }
        }
    }
    false
}

/// True when `dumpsys media_session` reports a playing session.
pub fn media_playing(dumpsys_media_session: &str) -> bool {
    let compact: String = dumpsys_media_session.chars().filter(|c| !c.is_whitespace()).collect();
    let needle = "state=PlaybackState{state=";
    let mut from = 0;
    while let Some(i) = compact[from..].find(needle) {
        let start = from + i + needle.len();
        let rest = &compact[start..];
        if let Some(v) = rest.strip_prefix('3') {
            match v.chars().next() {
                None | Some(',') | Some('}') | Some(';') => return true,
                Some(c) if !c.is_ascii_digit() => return true,
                _ => {}
            }
        }
        if rest.starts_with("STATE_PLAYING") {
            return true;
        }
        from = start;
    }
    false
}

/// Package part of `pkg/activity`.
pub fn front_package(focus: &str) -> Option<&str> {
    let f = focus.trim();
    let (pkg, act) = f.split_once('/')?;
    let pkg = pkg.rsplit(|c: char| c.is_whitespace() || c == '{').next().unwrap_or(pkg);
    let act = act.trim();
    (!pkg.is_empty() && !pkg.starts_with('.') && !act.is_empty()).then_some(pkg)
}

fn last_component_line(output: &str) -> Option<String> {
    for line in output.lines().rev() {
        let line = line.trim();
        for tok in line.split_whitespace() {
            if let Some((pkg, act)) = tok.split_once('/')
                && pkg.contains('.')
                && !act.is_empty()
                && pkg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
            {
                return Some(format!("{pkg}/{act}"));
            }
        }
    }
    None
}

/// Extract the package from `cmd package resolve-activity --brief`.
pub fn resolve_package(output: &str) -> Option<String> {
    let component = last_component_line(output)?;
    component.split_once('/').map(|(p, _)| p.to_string())
}

fn home_package_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Test helper: forget the cached home activity for a serial.
#[doc(hidden)]
pub fn clear_home_cache(serial: &str) {
    home_package_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(serial);
}

fn home_package(dev: &Device) -> Result<String, String> {
    let serial = dev.adb.serial().to_string();
    if let Some(p) = home_package_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&serial).cloned() {
        return Ok(p);
    }
    let out = dev
        .adb
        .shell(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME",
            Duration::from_secs(5),
        )
        .map_err(|_| "policy_refused: nav-only cannot read the home activity".to_string())?;
    let pkg = resolve_package(&out).ok_or_else(|| "policy_refused: nav-only cannot read the home activity".to_string())?;
    home_package_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(serial, pkg.clone());
    Ok(pkg)
}

fn check_policy(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    match policy_kind(dev) {
        PolicyKind::Observe => Err("policy_refused: observe-only device".into()),
        PolicyKind::NavOnly => {
            let code = match a {
                Action::Key { code } | Action::KeyWithMeta { code, .. } => *code,
                _ => return Err("policy_refused: nav-only allows only HOME and BACK".into()),
            };
            if code != keys::HOME && code != keys::BACK {
                return Err("policy_refused: nav-only allows only HOME and BACK".into());
            }
            let focus = dev.adb.focus().map_err(|_| "policy_refused: nav-only cannot read focus".to_string())?;
            let front = focus.as_deref().and_then(front_package);
            let home = home_package(dev)?;
            if front != Some(home.as_str()) {
                return Err("policy_refused: nav-only allows HOME/BACK only on the home screen".into());
            }
            let media = dev
                .adb
                .shell("dumpsys media_session", Duration::from_secs(5))
                .map_err(|_| "policy_refused: nav-only cannot read media state".to_string())?;
            if media_playing(&media) {
                return Err("policy_refused: nav-only refuses while media is playing".into());
            }
            Ok(())
        }
        PolicyKind::Harmless => match a {
            Action::Open { package } => {
                if dev.cfg.open_allow.iter().any(|p| p == package) {
                    Ok(())
                } else {
                    Err("policy_refused: package not in open_allow".into())
                }
            }
            Action::Key { code } | Action::KeyWithMeta { code, .. }
                if *code == keys::HOME || *code == keys::BACK =>
            {
                Ok(())
            }
            Action::Key { .. } | Action::KeyWithMeta { .. } => {
                Err("policy_refused: harmless allows only HOME and BACK keys".into())
            }
            Action::Tap { .. } | Action::Swipe { .. } => Err("policy_refused: harmless allows no taps or swipes".into()),
            Action::Text { .. } => Err("policy_refused: harmless allows no text".into()),
        },
        PolicyKind::Playground => Ok(()),
    }
}

fn check_keyguard(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    if let Action::Key { code } | Action::KeyWithMeta { code, .. } = a
        && (*code == keys::HOME || *code == keys::BACK)
    {
        return Ok(());
    }
    let out = shell_window(dev)?;
    if keyguard_showing(&out) {
        return Err("keyguard_refused".into());
    }
    Ok(())
}

/// Refuse `open` on policies that never allow it before resolving the
/// package (which may push the server jar or run list_apps on the device).
pub fn check_open_allowed_up_front(dev: &Device) -> Result<(), String> {
    match policy_kind(dev) {
        PolicyKind::Observe => Err("policy_refused: observe-only device".into()),
        PolicyKind::NavOnly => Err("policy_refused: nav-only allows only HOME and BACK".into()),
        PolicyKind::Harmless | PolicyKind::Playground => Ok(()),
    }
}

fn check_open_deny(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    if let Action::Open { package } = a
        && is_open_denied(dev, package)
    {
        return Err(format!("deny_package: {package}"));
    }
    Ok(())
}

fn current_front_package(dev: &Device) -> Option<String> {
    let shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
    shared.focus.as_deref().and_then(front_package).map(str::to_string)
}

/// Read the window fresh and require a real app focus. Fail closed on the
/// notification shade, RemoteInput/StatusBar/systemui, and unknown or non-app
/// focus so a missing parse can never silently disable the safety rules.
fn fresh_app_focus(dev: &Device) -> Result<(String, String), String> {
    let (fresh, window) = dev
        .adb
        .focus_with_window()
        .map_err(|_| "compose_guard: cannot read focus".to_string())?;
    if crate::adb::shade_or_remote_input_focused(&window) {
        return Err("compose_guard: notification shade or remote input focused".into());
    }
    let Some(focus) = fresh else {
        return Err("compose_guard: unknown focus".into());
    };
    let Some(pkg) = front_package(&focus).map(str::to_string) else {
        return Err("compose_guard: non-app focus".into());
    };
    if pkg == "com.android.systemui" {
        return Err("compose_guard: systemui focused".into());
    }
    Ok((focus, pkg))
}

/// Keys refused in compose packages: Android confirm keys (which press a
/// focused button) and keys that can move focus away from the text field.
fn is_compose_guard_key(code: u32) -> bool {
    matches!(
        code,
        23 | 66 | 62 | 160 // DPAD_CENTER, ENTER, SPACE, NUMPAD_ENTER
            | 61 // TAB
            | 19 | 20 | 21 | 22 // DPAD arrows
            | 92 | 93 // PAGE_UP, PAGE_DOWN
    )
}

fn check_compose_guard(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    let (points, cx, cy, enter, typed) = match a {
        Action::Tap { x, y, .. } => (None, Some(*x), Some(*y), false, false),
        Action::Swipe { from, to } => (Some((*from, *to)), None, None, false, false),
        Action::Key { code } | Action::KeyWithMeta { code, .. } if is_compose_guard_key(*code) => {
            (None, None, None, true, false)
        }
        Action::Text { .. } => (None, None, None, false, true),
        _ => return Ok(()),
    };
    if enter || typed {
        // Enter and text injection need a fresh app focus read, fail closed
        // when the focus is unknown/system UI/not an app, and must still match
        // the frame the model is acting on. This closes the in-batch
        // launcher->chat and notification-shade quick-reply paths.
        let (focus, pkg) = fresh_app_focus(dev)?;
        let shared_focus = {
            let shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.focus.clone()
        };
        if shared_focus.as_deref() != Some(focus.as_str()) {
            return Err(STALE_FOCUS.into());
        }
        if enter && is_compose_package(dev, &pkg) {
            return Err(format!("compose_guard: enter in {pkg}"));
        }
        return Ok(());
    }
    // Tap and Swipe must read the window fresh too: a shade/RemoteInput or
    // unknown focus must not fall back to the app name cached in Shared or
    // skip the bottom-of-screen compose guard (notification quick replies).
    let (_focus, pkg) = fresh_app_focus(dev)?;
    if !is_compose_package(dev, &pkg) {
        return Ok(());
    }
    let height = i64::from(dev.shared.lock().unwrap_or_else(|e| e.into_inner()).size.1);
    let threshold = height - compose_guard_px(dev);
    let in_guard = if let Some((x, y)) = cx.zip(cy) {
        let _ = x;
        i64::from(y) >= threshold
    } else if let Some((from, to)) = points {
        i64::from(from.1) >= threshold || i64::from(to.1) >= threshold
    } else {
        false
    };
    if in_guard {
        return Err(format!("compose_guard: tap in the send area of {pkg}"));
    }
    Ok(())
}

/// Fold text for label matching: lowercase, strip diacritics (including the
/// Turkish dotted/dotless i and cedilla), keep words separated by one space.
pub fn fold_text(s: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in s.chars() {
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        let mapped = match lower {
            'ç' => 'c',
            'ş' => 's',
            'ğ' => 'g',
            'ı' => 'i',
            'ö' => 'o',
            'ü' => 'u',
            'â' => 'a',
            'î' => 'i',
            'û' => 'u',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'á' | 'à' | 'ä' | 'ã' | 'å' => 'a',
            'í' | 'ì' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' => 'u',
            'ñ' => 'n',
            'ý' | 'ÿ' => 'y',
            c => c,
        };
        if mapped.is_alphanumeric() {
            for lc in mapped.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim_end().to_string()
}

fn contains_label(text: &str, labels: &[String]) -> Option<String> {
    let hay = fold_text(text);
    if hay.is_empty() {
        return None;
    }
    let words: Vec<&str> = hay.split_whitespace().collect();
    for label in labels {
        let kw = fold_text(label);
        let kws: Vec<&str> = kw.split_whitespace().collect();
        if kws.is_empty() || kws.len() > words.len() {
            continue;
        }
        if words.windows(kws.len()).any(|w| w == kws.as_slice()) {
            return Some(text.trim().to_string());
        }
    }
    None
}

fn deny_labels(dev: &Device) -> Vec<String> {
    DEFAULT_DENY_LABELS
        .iter()
        .map(|s| s.to_string())
        .chain(dev.cfg.extra_deny_labels.iter().cloned())
        .collect()
}

fn node_own_labels(n: &UiNode) -> impl Iterator<Item = &str> {
    [n.text.as_str(), n.desc.as_str()].into_iter().filter(|s| !s.trim().is_empty())
}

fn check_node_labels(n: &UiNode, labels: &[String]) -> Result<(), String> {
    for text in node_own_labels(n) {
        if let Some(hit) = contains_label(text, labels) {
            return Err(format!("deny_label: {hit:?}"));
        }
    }
    if n.clickable {
        fn walk(node: &UiNode, labels: &[String]) -> Result<(), String> {
            for text in node_own_labels(node) {
                if let Some(hit) = contains_label(text, labels) {
                    return Err(format!("deny_label: {hit:?}"));
                }
            }
            for c in &node.children {
                walk(c, labels)?;
            }
            Ok(())
        }
        for c in &n.children {
            walk(c, labels)?;
        }
    }
    Ok(())
}

fn node_path_at(roots: &[UiNode], x: i32, y: i32) -> Vec<&UiNode> {
    fn collect<'a>(
        n: &'a UiNode,
        x: i32,
        y: i32,
        path: &mut Vec<&'a UiNode>,
        best: &mut Vec<&'a UiNode>,
    ) {
        let [x1, y1, x2, y2] = n.bounds;
        if x < x1 || y < y1 || x >= x2 || y >= y2 {
            return;
        }
        path.push(n);
        if path.len() >= best.len() {
            *best = path.clone();
        }
        for c in &n.children {
            collect(c, x, y, path, best);
        }
        path.pop();
    }
    let mut best = Vec::new();
    let mut path = Vec::new();
    for r in roots {
        collect(r, x, y, &mut path, &mut best);
    }
    best
}

fn matching_tree(dev: &Device) -> Option<CachedTree> {
    let shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
    let focus = shared.focus.clone().unwrap_or_default();
    let thumb = shared.last_thumb.as_ref()?;
    let tree = shared.tree.clone()?;
    let fp = fingerprint(&focus, thumb);
    (tree.fingerprint == fp && tree.focus == focus).then_some(tree)
}

fn node_path_for<'a>(roots: &'a [UiNode], target: &UiNode) -> Vec<&'a UiNode> {
    fn walk<'a>(
        n: &'a UiNode,
        target: &UiNode,
        path: &mut Vec<&'a UiNode>,
        exact: &mut Option<Vec<&'a UiNode>>,
        any: &mut Option<Vec<&'a UiNode>>,
    ) {
        path.push(n);
        if n.bounds == target.bounds {
            if n.class == target.class
                && n.package == target.package
                && n.text == target.text
                && n.desc == target.desc
            {
                if exact.is_none() {
                    *exact = Some(path.clone());
                }
            } else if any.is_none() {
                *any = Some(path.clone());
            }
        }
        for c in &n.children {
            walk(c, target, path, exact, any);
        }
        path.pop();
    }
    let mut exact = None;
    let mut any = None;
    let mut path = Vec::new();
    for r in roots {
        walk(r, target, &mut path, &mut exact, &mut any);
    }
    exact.or(any).unwrap_or_default()
}

fn check_settings_toggle(n: &UiNode, front: Option<&str>) -> Result<(), String> {
    if n.checkable && (n.package == "com.android.settings" || front == Some("com.android.settings")) {
        return Err("deny_toggle: checkable control in com.android.settings".into());
    }
    Ok(())
}

fn check_deny(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    let Action::Tap { x, y, node } = a else { return Ok(()) };
    let labels = deny_labels(dev);
    let front = current_front_package(dev);

    if let Some(n) = node {
        check_node_labels(n, &labels)?;
        check_settings_toggle(n, front.as_deref())?;
        // The element press names a node from the fresh dump; find its path
        // in the cached tree so a clickable ancestor's label/toggle is also
        // checked (design section 6 rule 6).
        if let Some(tree) = matching_tree(dev) {
            let path = node_path_for(&tree.roots, n);
            if let Some(clickable) = path.iter().rev().find(|c| c.clickable) {
                check_node_labels(clickable, &labels)?;
                check_settings_toggle(clickable, front.as_deref())?;
            }
            if let Some(&deepest) = path.last() {
                check_node_labels(deepest, &labels)?;
                check_settings_toggle(deepest, front.as_deref())?;
            }
        }
        return Ok(());
    }

    let Some(tree) = matching_tree(dev) else { return Ok(()) };
    let path = node_path_at(&tree.roots, *x, *y);
    let Some(&deepest) = path.last() else {
        // No node under the point: fall back to `node_at` (kept for parity).
        let _ = node_at(&tree.roots, *x, *y);
        return Ok(());
    };
    check_node_labels(deepest, &labels)?;
    // The nearest clickable ancestor (or deepest itself if clickable).
    if let Some(clickable) = path.iter().rev().find(|n| n.clickable) {
        check_node_labels(clickable, &labels)?;
        check_settings_toggle(clickable, front.as_deref())?;
    }
    check_settings_toggle(deepest, front.as_deref())?;
    Ok(())
}

fn thumb_dimensions(dev: &Device) -> (u32, u32) {
    let shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
    shared.size
}

fn update_shared_after_refusal(dev: &Device, thumb: Option<Thumb>, focus: Option<String>) {
    let recorded = thumb.clone();
    {
        let mut shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = thumb {
            shared.last_thumb = Some(t);
        }
        shared.focus = focus.clone();
    }
    crate::capture::reset_recent(dev, recorded, focus);
}

fn cell_for(thumb: &Thumb, size: (u32, u32), x: i32, y: i32) -> (i64, i64) {
    let sw = if size.0 > 0 { size.0 } else { thumb.w.saturating_mul(8).max(1) };
    let sh = if size.1 > 0 { size.1 } else { thumb.h.saturating_mul(8).max(1) };
    let cx = (i64::from(x) * i64::from(thumb.w) / i64::from(sw)).clamp(0, i64::from(thumb.w) - 1);
    let cy = (i64::from(y) * i64::from(thumb.h) / i64::from(sh)).clamp(0, i64::from(thumb.h) - 1);
    (cx, cy)
}

/// Mean absolute grayscale difference in a 31x31-cell window around (x, y).
pub fn window_diff(old: &Thumb, new: &Thumb, size: (u32, u32), x: i32, y: i32) -> f64 {
    if old.w != new.w || old.h != new.h || old.w == 0 || old.h == 0 {
        return 255.0;
    }
    let (cx, cy) = cell_for(old, size, x, y);
    let half = THUMB_WINDOW_CELLS / 2;
    let x0 = (cx - half).max(0) as u32;
    let x1 = (cx + half).min(i64::from(old.w) - 1) as u32;
    let y0 = (cy - half).max(0) as u32;
    let y1 = (cy + half).min(i64::from(old.h) - 1) as u32;
    let mut sum: u64 = 0;
    let mut n: u64 = 0;
    for yy in y0..=y1 {
        for xx in x0..=x1 {
            let i = (yy * old.w + xx) as usize;
            let a = old.px.get(i).copied().unwrap_or(0) as i32;
            let b = new.px.get(i).copied().unwrap_or(0) as i32;
            sum += (a - b).unsigned_abs() as u64;
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { sum as f64 / n as f64 }
}

fn check_fresh(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    let (from, to) = match a {
        Action::Tap { x, y, .. } => ((*x, *y), None),
        Action::Swipe { from, to } => (*from, Some(*to)),
        _ => return Ok(()),
    };
    let fresh_focus = dev.adb.focus().map_err(|e| format!("stale_target: {e}"))?;
    let recent = crate::capture::recent_frames(dev);
    let (shared_focus, old_thumb) = {
        let shared = dev.shared.lock().unwrap_or_else(|e| e.into_inner());
        (shared.focus.clone(), shared.last_thumb.clone())
    };
    let focus_changed = fresh_focus != shared_focus
        || recent.iter().any(|frame| frame.focus != fresh_focus);
    if focus_changed {
        let thumb = crate::capture::fresh_thumb(dev).ok();
        update_shared_after_refusal(dev, thumb, fresh_focus);
        return Err(STALE_FOCUS.into());
    }
    let fresh = crate::capture::fresh_thumb(dev)?;
    let Some(old) = old_thumb else {
        update_shared_after_refusal(dev, Some(fresh), fresh_focus);
        return Err("stale_target: no frame thumbnail".into());
    };
    let size = thumb_dimensions(dev);
    let differs = |old: &Thumb| {
        if old.w != fresh.w || old.h != fresh.h {
            return true;
        }
        if window_diff(old, &fresh, size, from.0, from.1) > THUMB_DIFF_LIMIT {
            return true;
        }
        if let Some(to) = to {
            window_diff(old, &fresh, size, to.0, to.1) > THUMB_DIFF_LIMIT
        } else {
            false
        }
    };
    // Compare against the latest shared frame and every frame grabbed since
    // the previous command batch ended: if any possible planning frame shows
    // a different screen, the target is stale.
    let changed = differs(&old) || recent.iter().any(|frame| differs(&frame.thumb));
    if changed {
        update_shared_after_refusal(dev, Some(fresh), fresh_focus);
        return Err(if to.is_some() { STALE_SWIPE } else { STALE_TAP }.into());
    }
    Ok(())
}

/// Check one planned action against every safety rule, in order.
pub fn check(dev: &Device, a: &Action<'_>) -> Result<(), String> {
    check_policy(dev, a)?;
    check_keyguard(dev, a)?;
    check_open_deny(dev, a)?;
    check_compose_guard(dev, a)?;
    check_deny(dev, a)?;
    check_fresh(dev, a)?;
    Ok(())
}

/// A second tap gets the full check; a same-spot double tap is checked once
/// and then injected as one gesture by the input backend.
pub fn check_repeat_tap(dev: &Device, x: i32, y: i32) -> Result<(), String> {
    check(dev, &Action::Tap { x, y, node: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keyguard_fixtures_for_android_10_11_and_14() {
        // Real unlocked ColorOS/Android 10 (Oppo) output: none of the older
        // keys are present, and showingAndNotOccluded is true while unlocked.
        let oppo_a10 = "WINDOW MANAGER POLICY STATE (dumpsys window policy)
    mKeyguardOccluded=false mKeyguardOccludedChanged=false mPendingKeyguardOccluded=false
    mAllowLockscreenWhenOnDisplays=false mLockScreenTimeout=1800000 mLockScreenTimerActive=false
    KeyguardServiceDelegate
      showing=false
      showingAndNotOccluded=true
      inputRestricted=false
      occluded=false
      secure=true
      dreaming=false
      systemIsReady=true
      deviceHasKeyguard=true
      enabled=true
      currentUser=-10000
      bootCompleted=true
      screenState=SCREEN_STATE_ON
      interactiveState=INTERACTIVE_STATE_AWAKE
      KeyguardStateMonitor
        mIsShowing=false
        mSimSecure=false
        mInputRestricted=false
        mTrusted=false
        mCurrentUserId=0
    mShowingDream=false mDreamingLockscreen=false mDreamingSleepToken=null
    mStatusBar=Window{db642c7 u0 StatusBar} isStatusBarKeyguard=false
";
        let a11 = "WINDOW MANAGER WINDOWS (dumpsys window windows)\n  mCurrentFocus=Window{a1 u0 com.android.launcher3/com.android.launcher3.uio.mLauncher}\n  isKeyguardShowing=true\n";
        let a14 = "WINDOW MANAGER STATE\n  mKeyguardShowing=true\n  mShowingLockscreen=false\n";
        let unlocked = "  mShowingLockscreen=false isStatusBarKeyguard=false\n  isKeyguardShowing=false\n  mDreamingLockscreen=false\n";
        assert!(!keyguard_showing(oppo_a10));
        assert!(keyguard_showing(a11));
        assert!(keyguard_showing(a14));
        assert!(!keyguard_showing(unlocked));
        let dreaming = "mDreamingLockscreen=true\n";
        assert!(keyguard_showing(dreaming));
        assert!(keyguard_showing("mStatusBar=Window{db642c7 u0 StatusBar} isStatusBarKeyguard=true\n"));
        assert!(keyguard_showing("      KeyguardStateMonitor\n        mIsShowing=true\n"));
        assert!(keyguard_showing(
            "    KeyguardServiceDelegate\n      showing=true\n      showingAndNotOccluded=false\n"
        ));
        // showingAndNotOccluded alone is true even on the unlocked screen.
        assert!(!keyguard_showing(
            "    KeyguardServiceDelegate\n      showing=false\n      showingAndNotOccluded=true\n"
        ));
    }

    #[test]
    fn parses_media_playback_state() {
        let playing = "  state=PlaybackState {state=3, position=123, speed=1.0}\n";
        assert!(media_playing(playing));
        let paused = "  state=PlaybackState {state=2, position=123, speed=0.0}\n";
        assert!(!media_playing(paused));
        let stopped = "state=PlaybackState {state=1}";
        assert!(!media_playing(stopped));
        assert!(!media_playing("no media sessions"));
    }

    #[test]
    fn folds_and_matches_whole_words_with_turkish_diacritics() {
        assert_eq!(fold_text("Gönder"), "gonder");
        assert_eq!(fold_text("SİL"), "sil");
        assert_eq!(fold_text("Çıkış Yap"), "cikis yap");
        let labels: Vec<String> = DEFAULT_DENY_LABELS.iter().map(|s| s.to_string()).collect();
        assert!(contains_label("Send now", &labels).is_some());
        assert!(contains_label("Gönder", &labels).is_some());
        assert!(contains_label("Abone Ol", &labels).is_some());
        assert!(contains_label("Sign Out", &labels).is_some());
        assert!(contains_label("Sending", &labels).is_none());
        assert!(contains_label("Sil", &labels).is_some());
        assert!(contains_label("Reset password", &labels).is_some());
    }

    #[test]
    fn parses_front_packages_and_resolved_components() {
        assert_eq!(front_package("com.android.settings/.Settings"), Some("com.android.settings"));
        assert_eq!(front_package("Window{1 u0 com.foo/.Bar}"), Some("com.foo"));
        assert_eq!(front_package("null"), None);
        let out = "priority=0 ...\ncom.android.launcher3/.Launcher\n";
        assert_eq!(resolve_package(out).as_deref(), Some("com.android.launcher3"));
    }

    fn focused_device(serial: &str, policy: crate::config::Policy, focus: &str) -> Device {
        use std::sync::Arc;
        use crate::config::DeviceConfig;
        use crate::device::Shared;
        use crate::testing::FakeAdb;
        use freefall_client_core::privacy::TargetBinding;

        let fake = Arc::new(FakeAdb::new());
        fake.on(
            "dumpsys window",
            format!(
                "  mCurrentFocus=Window{{a1 u0 {focus}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n"
            ),
        );
        let cfg = DeviceConfig { serial: serial.into(), policy, ..DeviceConfig::default() };
        Device {
            name: "test".into(),
            cfg,
            adb: fake.adb(serial),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared { focus: Some(focus.into()), size: (640, 800), ..Shared::default() }),
            boot_id: "boot".into(),
        }
    }

    #[test]
    fn compose_guard_refuses_enter_in_compose_packages_and_allows_other_apps() {
        // Confirm keys, Tab, arrows and page keys are all refused in compose
        // packages, including when a modifier meta is held (Shift+Tab).
        let refused = [
            (66u32, 0u32),
            (160, 0),
            (62, 0),
            (23, 0),
            (61, 0),
            (61, keys::meta::SHIFT),
            (19, 0),
            (20, 0),
            (21, 0),
            (22, 0),
            (92, 0),
            (93, 0),
        ];
        for pkg in [
            "com.whatsapp",
            "com.google.android.apps.messaging",
            "org.telegram.messenger",
            "com.example.chat",
        ] {
            let mut dev = focused_device(
                &format!("s-enter-{pkg}"),
                crate::config::Policy::Playground,
                &format!("{pkg}/.Main"),
            );
            dev.cfg.extra_compose_packages = vec!["com.example.chat".into()];
            for (code, meta) in refused {
                assert_eq!(
                    check(&dev, &Action::Key { code }),
                    Err(format!("compose_guard: enter in {pkg}")),
                    "{pkg} key {code}"
                );
                assert_eq!(
                    check(&dev, &Action::KeyWithMeta { code, meta }),
                    Err(format!("compose_guard: enter in {pkg}")),
                    "{pkg} key {code} meta {meta}"
                );
            }
            // HOME and BACK stay allowed even in compose packages.
            assert_eq!(check(&dev, &Action::Key { code: keys::HOME }), Ok(()), "{pkg} home");
            assert_eq!(check(&dev, &Action::Key { code: keys::BACK }), Ok(()), "{pkg} back");
        }
        let settings = focused_device(
            "s-enter-settings",
            crate::config::Policy::Playground,
            "com.android.settings/.Settings",
        );
        for (code, meta) in refused {
            assert_eq!(check(&settings, &Action::Key { code }), Ok(()), "settings key {code}");
            assert_eq!(
                check(&settings, &Action::KeyWithMeta { code, meta }),
                Ok(()),
                "settings key {code} meta {meta}"
            );
        }
    }

    #[test]
    fn repeat_tap_rechecks_cheap_rules_and_focus() {
        let dev = focused_device(
            "s-repeat-compose",
            crate::config::Policy::Playground,
            "com.whatsapp/.Chat",
        );
        assert_eq!(
            check_repeat_tap(&dev, 100, 700),
            Err("compose_guard: tap in the send area of com.whatsapp".into())
        );
        let settings = focused_device(
            "s-repeat-focus",
            crate::config::Policy::Playground,
            "com.android.settings/.Settings",
        );
        {
            let mut sh = settings.shared.lock().unwrap();
            sh.focus = Some("com.other/.Main".into());
        }
        assert_eq!(check_repeat_tap(&settings, 100, 100), Err(STALE_FOCUS.into()));
        // A focus refusal records the fresh focus for the next frame.
        assert_eq!(
            settings.shared.lock().unwrap().focus.as_deref(),
            Some("com.android.settings/.Settings")
        );
    }

    fn controllable_device(
        serial: &str,
        policy: crate::config::Policy,
        focus: &str,
    ) -> (Device, std::sync::Arc<crate::testing::FakeAdb>) {
        use std::sync::Arc;
        use crate::config::DeviceConfig;
        use crate::device::Shared;
        use crate::testing::FakeAdb;
        use freefall_client_core::privacy::TargetBinding;

        let fake = Arc::new(FakeAdb::new());
        fake.on(
            "dumpsys window",
            format!(
                "  mCurrentFocus=Window{{a1 u0 {focus}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n"
            ),
        );
        let cfg = DeviceConfig { serial: serial.into(), policy, ..DeviceConfig::default() };
        let dev = Device {
            name: "test".into(),
            cfg,
            adb: fake.adb(serial),
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared { focus: Some(focus.into()), size: (640, 800), ..Shared::default() }),
            boot_id: "boot".into(),
        };
        (dev, fake)
    }

    fn test_png(w: u32, h: u32, gray: u8) -> Vec<u8> {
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

    fn gray_thumb(w: u32, h: u32, gray: u8) -> Thumb {
        Thumb { w: w / 8, h: h / 8, px: vec![gray; ((w / 8) * (h / 8)) as usize] }
    }

    #[test]
    fn compose_guard_refuses_text_and_enter_after_in_batch_focus_change() {
        let (mut dev, fake) = controllable_device(
            "s-inbatch",
            crate::config::Policy::Playground,
            "com.android.launcher3/.Launcher",
        );
        dev.cfg.extra_compose_packages = vec!["com.example.chat".into()];
        // A tap opened a compose app during the batch, but the last frame's
        // Shared.focus still says launcher. Text and Enter must both re-read
        // focus fresh and refuse instead of trusting the old launcher frame.
        fake.on(
            "dumpsys window",
            "  mCurrentFocus=Window{a1 u0 com.example.chat/.Main}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
        );
        assert_eq!(safety_check_text(&dev), Err(STALE_FOCUS.into()));
        assert_eq!(safety_check_enter(&dev), Err(STALE_FOCUS.into()));
        // Even if a fresh frame updates Shared.focus to the compose app, Enter
        // stays blocked while Text is allowed.
        dev.shared.lock().unwrap().focus = Some("com.example.chat/.Main".into());
        assert_eq!(safety_check_enter(&dev), Err("compose_guard: enter in com.example.chat".into()));
        assert_eq!(safety_check_text(&dev), Ok(()));
    }

    fn safety_check_text(dev: &Device) -> Result<(), String> {
        check(dev, &Action::Text { len: 2 })
    }

    fn safety_check_enter(dev: &Device) -> Result<(), String> {
        check(dev, &Action::Key { code: 66 })
    }

    #[test]
    fn compose_guard_refuses_shade_remote_input_systemui_and_unknown_focus() {
        for (serial, window) in [
            (
                "s-shade",
                "  mCurrentFocus=Window{a1 u0 NotificationShade}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
            ),
            (
                "s-remote",
                "  mCurrentFocus=Window{a1 u0 RemoteInput}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
            ),
            (
                "s-systemui",
                "  mCurrentFocus=Window{a1 u0 com.android.systemui/com.android.systemui.statusbar.phone.StatusBar}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
            ),
            (
                "s-nofocus",
                "  mCurrentFocus=null\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
            ),
        ] {
            let (dev, fake) = controllable_device(
                serial,
                crate::config::Policy::Playground,
                "com.whatsapp/.Chat",
            );
            fake.on("dumpsys window", window);
            assert!(safety_check_enter(&dev).is_err(), "{serial} enter should be refused");
            assert!(safety_check_text(&dev).is_err(), "{serial} text should be refused");
            // Non-enter keys do not go through the compose focus validation.
            assert_eq!(check(&dev, &Action::Key { code: 4 }), Ok(()), "{serial}");
        }
    }

    #[test]
    fn compose_guard_refuses_shade_remote_input_systemui_and_unknown_taps_everywhere() {
        let fixtures = [
            (
                "s-tap-shade",
                "  mCurrentFocus=Window{a1 u0 NotificationShade}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
                "compose_guard: notification shade or remote input focused",
            ),
            (
                "s-tap-remote",
                "  mCurrentFocus=Window{a1 u0 RemoteInput}\n  mFocusedApp=ActivityRecord{2 u0 com.whatsapp/.Chat t7}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
                "compose_guard: notification shade or remote input focused",
            ),
            (
                "s-tap-systemui",
                "  mCurrentFocus=Window{a1 u0 com.android.systemui/com.android.systemui.statusbar.phone.StatusBar}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
                "compose_guard: notification shade or remote input focused",
            ),
            (
                "s-tap-nofocus",
                "  mCurrentFocus=null\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n",
                "compose_guard: unknown focus",
            ),
        ];
        for (serial, window, expected) in fixtures {
            let (dev, fake) = controllable_device(
                serial,
                crate::config::Policy::Playground,
                "com.whatsapp/.Chat",
            );
            fake.on("dumpsys window", window);
            // Both the bottom-300px send area (height 800 -> y >= 500) and
            // mid-screen taps must fail closed while shade/unknown focus is up.
            for y in [700, 400] {
                assert_eq!(
                    check(&dev, &Action::Tap { x: 100, y, node: None }),
                    Err(expected.into()),
                    "{serial} tap y={y}"
                );
            }
            assert_eq!(
                check(&dev, &Action::Swipe { from: (100, 700), to: (100, 100) }),
                Err(expected.into()),
                "{serial} swipe"
            );
            // HOME and BACK stay allowed.
            assert_eq!(check(&dev, &Action::Key { code: 3 }), Ok(()), "{serial} home");
            assert_eq!(check(&dev, &Action::Key { code: 4 }), Ok(()), "{serial} back");
        }
    }

    #[test]
    fn fresh_check_refuses_when_any_recent_grab_differs_from_the_planning_frame() {
        let (dev, fake) = controllable_device(
            "s-ring",
            crate::config::Policy::Playground,
            "com.example/.Main",
        );
        fake.on("exec-out screencap | gzip -1", test_png(640, 800, 200));
        let first = gray_thumb(640, 800, 100);
        let second = gray_thumb(640, 800, 200);
        crate::capture::clear_recent(&dev);
        crate::capture::record_recent(&dev, first, Some("com.example/.Main".into()));
        crate::capture::record_recent(&dev, second.clone(), Some("com.example/.Main".into()));
        {
            let mut sh = dev.shared.lock().unwrap();
            sh.last_thumb = Some(second);
            sh.focus = Some("com.example/.Main".into());
        }
        // The fresh capture matches the latest grab, but the earlier grab from
        // the same command window shows a different screen: refuse as stale.
        assert_eq!(safety_check_tap(&dev), Err(STALE_TAP.into()));
        // Refusal resets the history to the fresh frame, so a retry passes.
        assert_eq!(safety_check_tap(&dev), Ok(()));
        crate::capture::clear_recent(&dev);
    }

    fn safety_check_tap(dev: &Device) -> Result<(), String> {
        check(dev, &Action::Tap { x: 100, y: 100, node: None })
    }

    #[test]
    fn window_diff_limits_to_the_31_cell_window() {
        let old = Thumb { w: 64, h: 64, px: vec![100; 64 * 64] };
        let mut new = old.clone();
        for y in 0..64 {
            for x in 0..64 {
                if x > 20 && x < 43 && y > 20 && y < 43 {
                    new.px[y * 64 + x] = 140;
                }
            }
        }
        let far = window_diff(&old, &new, (64 * 8, 64 * 8), 2 * 8, 2 * 8);
        assert!(far <= THUMB_DIFF_LIMIT, "far diff {far}");
        let near = window_diff(&old, &new, (64 * 8, 64 * 8), 32 * 8, 32 * 8);
        assert!(near > THUMB_DIFF_LIMIT, "near diff {near}");
    }
}
