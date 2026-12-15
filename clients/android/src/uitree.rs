//! uiautomator dumps, XML parsing and the background tree cache.
//!
//! A dump runs `adb -s S exec-out uiautomator dump /dev/tty`, which returns the
//! hierarchy XML followed by a status line. One dump at a time per device (a
//! mutex keyed by serial), a 20 s timeout, and one retry on
//! `ERROR: could not get idle state`.
//!
//! Because a dump can take seconds, a background worker per device watches the
//! screen fingerprint (focus plus the 1/8-scale thumbnail) and stores a fresh
//! [`CachedTree`] in `Shared`. Consumers only accept a tree whose fingerprint
//! still matches the current screen.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::device::{CachedTree, Device, UiNode, fingerprint};

/// Timeout of a single `uiautomator dump` command.
pub const DUMP_TIMEOUT: Duration = Duration::from_secs(20);

/// How long `Accessibility::tree` waits for a fresh tree. A cold dump on a
/// slow phone takes 2-3 s, and the wait scales with the measured dump time.
pub const TREE_WAIT: Duration = Duration::from_secs(4);

/// How long a screen fingerprint must stay unchanged before the worker starts
/// a dump (one capture interval).
pub const CAPTURE_INTERVAL: Duration = Duration::from_secs(1);

/// Exponential back-off after a discarded or failed dump.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Minimum gap between repeated identical worker error log lines.
const LOG_INTERVAL: Duration = Duration::from_secs(30);

/// The command passed to `adb exec-out`.
pub const DUMP_COMMAND: &str = "uiautomator dump /dev/tty";

/// Parse one uiautomator hierarchy document into its root nodes.
pub fn parse_hierarchy(xml: &str) -> Result<Vec<UiNode>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("bad uiautomator xml: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "hierarchy" {
        return Err(format!(
            "expected <hierarchy>, got <{}>",
            root.tag_name().name()
        ));
    }
    let mut roots = Vec::new();
    for child in root.children().filter(|n| n.is_element()) {
        if child.tag_name().name() == "node" {
            roots.push(parse_node(child));
        }
    }
    Ok(roots)
}

fn attr_bool(node: roxmltree::Node<'_, '_>, name: &str, default: bool) -> bool {
    node.attribute(name)
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(default)
}

fn parse_node(node: roxmltree::Node<'_, '_>) -> UiNode {
    let class = node.attribute("class").unwrap_or("").to_string();
    let bounds = node
        .attribute("bounds")
        .and_then(parse_bounds)
        .unwrap_or([0, 0, 0, 0]);
    let editable = attr_bool(node, "editable", false)
        || class.ends_with("EditText")
        || class.ends_with("AutoCompleteTextView");
    let mut children = Vec::new();
    for child in node
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == "node")
    {
        children.push(parse_node(child));
    }
    UiNode {
        class,
        package: node.attribute("package").unwrap_or("").to_string(),
        text: node.attribute("text").unwrap_or("").to_string(),
        desc: node.attribute("content-desc").unwrap_or("").to_string(),
        res_id: node.attribute("resource-id").unwrap_or("").to_string(),
        hint: node.attribute("hint").unwrap_or("").to_string(),
        bounds,
        clickable: attr_bool(node, "clickable", false),
        enabled: attr_bool(node, "enabled", true),
        editable,
        password: attr_bool(node, "password", false),
        checkable: attr_bool(node, "checkable", false),
        children,
    }
}

/// Parse `[x1,y1][x2,y2]` from a uiautomator `bounds` attribute.
pub fn parse_bounds(s: &str) -> Option<[i32; 4]> {
    let mut nums = Vec::with_capacity(4);
    for part in s.split(|c: char| !(c.is_ascii_digit() || c == '-')) {
        if part.is_empty() {
            continue;
        }
        nums.push(part.parse::<i32>().ok()?);
    }
    if nums.len() == 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

/// Extract the hierarchy XML from the raw `/dev/tty` output, which has a status
/// line after the closing `</hierarchy>`.
pub fn extract_xml(text: &str) -> Option<&str> {
    let end = text.rfind("</hierarchy>")? + "</hierarchy>".len();
    let body = &text[..end];
    let hierarchy = body.find("<hierarchy")?;
    let start = body
        .find("<?xml")
        .map(|decl| decl.min(hierarchy))
        .unwrap_or(hierarchy);
    Some(&text[start..end])
}

/// Parse the raw bytes returned by `uiautomator dump /dev/tty`.
pub fn parse_dump(bytes: &[u8]) -> Result<Vec<UiNode>, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| "uiautomator dump is not utf-8".to_string())?;
    let xml = extract_xml(text).ok_or_else(|| "uiautomator dump has no hierarchy".to_string())?;
    parse_hierarchy(xml)
}

fn is_idle_error(text: &str) -> bool {
    text.contains("could not get idle state")
}

type LockTable = Mutex<HashMap<String, Weak<Mutex<()>>>>;

fn dump_locks() -> &'static LockTable {
    static LOCKS: OnceLock<LockTable> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One dump mutex per device serial. Weak references let finished locks go.
fn dump_lock(serial: &str) -> Arc<Mutex<()>> {
    let mut table = dump_locks().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = table.get(serial).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    table.insert(serial.to_string(), Arc::downgrade(&lock));
    lock
}

fn dump_tree_locked(dev: &Device) -> Result<Vec<UiNode>, String> {
    let mut retried = false;
    loop {
        match dev.adb.exec_out(DUMP_COMMAND, DUMP_TIMEOUT) {
            Ok(bytes) => {
                let raw = String::from_utf8_lossy(&bytes);
                if is_idle_error(&raw) {
                    if !retried {
                        retried = true;
                        continue;
                    }
                    return Err("uiautomator dump failed: could not get idle state".into());
                }
                return parse_dump(&bytes);
            }
            Err(e) => {
                if is_idle_error(&e) {
                    if !retried {
                        retried = true;
                        continue;
                    }
                    return Err("uiautomator dump failed: could not get idle state".into());
                }
                return Err(e);
            }
        }
    }
}

/// Dump the current UI hierarchy synchronously. Serialised per device, with a
/// 20 s timeout per attempt and one retry when uiautomator cannot reach idle.
pub fn dump_tree(dev: &Device) -> Result<Vec<UiNode>, String> {
    let lock = dump_lock(dev.adb.serial());
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    dump_tree_locked(dev)
}

/// The current screen fingerprint and focus, if a capture has recorded both.
pub fn current_fingerprint(dev: &Device) -> Option<(u64, String)> {
    let shared = dev.shared();
    let focus = shared.focus.clone()?;
    let thumb = shared.last_thumb.as_ref()?;
    Some((fingerprint(&focus, thumb), focus))
}

/// Dump now and store the tree only if the screen did not change during the
/// dump. This is what keeps a cached tree tied to the screen it came from.
/// Re-checks the cache under the dump lock so an on-demand refresh and the
/// background worker do not dump the same settled screen twice.
pub fn refresh_tree(dev: &Device) -> Result<CachedTree, String> {
    let Some((fp, focus)) = current_fingerprint(dev) else {
        return Err("no screen state for a UI-tree dump".into());
    };
    let lock = dump_lock(dev.adb.serial());
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    {
        let shared = dev.shared();
        if let Some(tree) = &shared.tree {
            if tree.fingerprint == fp && tree.focus == focus {
                return Ok(tree.clone());
            }
        }
    }
    if current_fingerprint(dev).map(|(now, _)| now) != Some(fp) {
        return Err("screen changed during UI-tree dump".into());
    }
    let started = Instant::now();
    let roots = dump_tree_locked(dev)?;
    dev.shared().last_dump = Some(started.elapsed());
    let mut shared = dev.shared();
    let current = shared
        .focus
        .clone()
        .zip(shared.last_thumb.as_ref())
        .map(|(f, thumb)| (fingerprint(&f, thumb), f));
    match current {
        Some((fp_now, focus_now)) if fp_now == fp && focus_now == focus => {
            let tree = CachedTree {
                fingerprint: fp,
                focus,
                at: Instant::now(),
                roots,
            };
            shared.tree = Some(tree.clone());
            Ok(tree)
        }
        _ => Err("screen changed during UI-tree dump".into()),
    }
}

/// Start an immediate tree refresh for the current screen fingerprint when
/// nobody is already refreshing it. `Accessibility::tree` calls this on a
/// cache miss, skipping the worker's stability wait because a turn is waiting.
pub fn request_refresh(dev: &Arc<Device>) -> bool {
    let Some((fp, focus)) = current_fingerprint(dev) else {
        return false;
    };
    {
        let mut shared = dev.shared();
        if let Some(tree) = &shared.tree {
            if tree.fingerprint == fp && tree.focus == focus {
                return false;
            }
        }
        if shared.refreshing == Some(fp) {
            return true;
        }
        shared.refreshing = Some(fp);
    }
    let d = Arc::clone(dev);
    let name = format!("uitree-ondemand-{}", dev.name);
    match thread::Builder::new().name(name.clone()).spawn(move || {
        let _ = refresh_tree(&d);
        let mut shared = d.shared();
        if shared.refreshing == Some(fp) {
            shared.refreshing = None;
        }
    }) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("uitree {name}: on-demand spawn failed: {e}");
            let mut shared = dev.shared();
            if shared.refreshing == Some(fp) {
                shared.refreshing = None;
            }
            false
        }
    }
}

/// Handle for a device's background UI-tree worker. Dropping it stops the
/// thread and waits for any in-progress dump to finish.
pub struct TreeWorker {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TreeWorker {
    pub fn spawn(dev: Arc<Device>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let name = format!("uitree-{}", dev.name);
        let handle = match thread::Builder::new()
            .name(name.clone())
            .spawn(move || worker_loop(dev, stop_thread))
        {
            Ok(handle) => Some(handle),
            Err(e) => {
                eprintln!("uitree {name}: worker spawn failed: {e}");
                None
            }
        };
        TreeWorker { stop, handle }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

impl Drop for TreeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawn the background UI-tree worker for one device.
pub fn spawn_worker(dev: Arc<Device>) -> TreeWorker {
    TreeWorker::spawn(dev)
}

fn worker_loop(dev: Arc<Device>, stop: Arc<AtomicBool>) {
    // The fingerprint we last saw and when it first appeared. A dump only
    // starts after it has stayed unchanged for one capture interval, so a
    // playing video or scrolling screen does not keep uiautomator busy.
    let mut candidate: Option<(u64, String, Instant)> = None;
    let mut backoff = BACKOFF_MIN;
    let mut retry_at: Option<Instant> = None;
    let mut last_log: Option<(Instant, String)> = None;
    while !stop.load(Ordering::Relaxed) {
        let Some((fp, focus)) = current_fingerprint(&dev) else {
            candidate = None;
            sleep_poll(&stop);
            continue;
        };
        let up_to_date = {
            let shared = dev.shared();
            matches!(
                &shared.tree,
                Some(tree) if tree.fingerprint == fp && tree.focus == focus
            )
        };
        if up_to_date {
            candidate = None;
            backoff = BACKOFF_MIN;
            retry_at = None;
            last_log = None;
            sleep_poll(&stop);
            continue;
        }
        if let Some(until) = retry_at {
            if Instant::now() < until {
                sleep_poll(&stop);
                continue;
            }
            retry_at = None;
        }
        match &candidate {
            Some((cfp, cfocus, since)) if *cfp == fp && cfocus == &focus => {
                if since.elapsed() < CAPTURE_INTERVAL {
                    sleep_poll(&stop);
                    continue;
                }
            }
            _ => {
                candidate = Some((fp, focus, Instant::now()));
                sleep_poll(&stop);
                continue;
            }
        }
        match refresh_tree(&dev) {
            Ok(_) => {
                candidate = None;
                backoff = BACKOFF_MIN;
                retry_at = None;
                last_log = None;
            }
            Err(err) => {
                let now = Instant::now();
                let should_log = match &last_log {
                    Some((at, last)) => last != &err || now.duration_since(*at) >= LOG_INTERVAL,
                    None => true,
                };
                if should_log {
                    eprintln!("uitree {}: dump failed: {err}", dev.name);
                    last_log = Some((now, err));
                }
                retry_at = Some(now + backoff);
                backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
            }
        }
        sleep_poll(&stop);
    }
}

fn sleep_poll(stop: &AtomicBool) {
    for _ in 0..4 {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}
