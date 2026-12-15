//! `open "App"`: launch an installed application by name.
//!
//! The name is matched against the XDG `.desktop` files (Name, GenericName,
//! their translations, or the desktop file id), case-insensitively. Exactly
//! one match is launched with `kioclient exec <path>` on KDE or
//! `gtk-launch <id>` elsewhere; anything else is `open_not_found`. Only the
//! `Exec` of a desktop file the user installed ever runs: the brain's text is
//! never used as a command line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// XDG data dirs in precedence order: `$XDG_DATA_HOME` (or
/// `~/.local/share`), then `$XDG_DATA_DIRS` (or `/usr/local/share:/usr/share`).
pub fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        Some(d) => dirs.push(PathBuf::from(d)),
        None => {
            if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
                dirs.push(PathBuf::from(h).join(".local/share"));
            }
        }
    }
    let sys = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty());
    dirs.extend(
        sys.as_deref()
            .unwrap_or("/usr/local/share:/usr/share")
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );
    dirs
}

struct Entry {
    path: PathBuf,
    names: Vec<String>,
    hidden: bool,
}

/// Parse the `[Desktop Entry]` group: names, and whether it is hidden or not
/// an application.
fn parse_entry(path: &Path) -> Option<Entry> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_main = false;
    let mut names = Vec::new();
    let mut hidden = false;
    let mut app = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        let base = k.split('[').next().unwrap_or(k);
        match base {
            "Name" | "GenericName" if !v.is_empty() => names.push(v.to_lowercase()),
            "Hidden" => hidden |= v.eq_ignore_ascii_case("true"),
            "Type" => app = v == "Application",
            _ => {}
        }
    }
    Some(Entry { path: path.to_path_buf(), names, hidden: hidden || !app })
}

fn walk(base: &Path, dir: &Path, depth: u32, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() && depth < 4 {
            walk(base, &p, depth + 1, out);
        } else if p.extension().is_some_and(|x| x == "desktop")
            && let Ok(rel) = p.strip_prefix(base)
        {
            // Desktop file id: the path below applications/, '/' → '-'.
            let id = rel.to_string_lossy().replace('/', "-");
            out.push((id, p));
        }
    }
}

/// The one `.desktop` file that matches `name` under `<dir>/applications` for
/// each XDG data dir in `dirs` (earlier dirs shadow later ones with the same
/// id). Errors are `open_not_found` with the reason after the colon.
pub fn find_desktop(name: &str, dirs: &[PathBuf]) -> Result<PathBuf, String> {
    let want = name.trim().to_lowercase();
    if want.is_empty() {
        return Err("open_not_found: empty name".into());
    }
    let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
    for d in dirs {
        let base = d.join("applications");
        let mut found = Vec::new();
        walk(&base, &base, 0, &mut found);
        for (id, p) in found {
            by_id.entry(id).or_insert(p);
        }
    }
    let want_id = want.strip_suffix(".desktop").unwrap_or(&want).to_string();
    let mut matches = Vec::new();
    for (id, path) in &by_id {
        let Some(entry) = parse_entry(path) else { continue };
        if entry.hidden {
            continue;
        }
        let lid = id.to_lowercase();
        let stem = lid.strip_suffix(".desktop").unwrap_or(&lid);
        // Reverse-DNS ids also match on their last part (org.kde.kate → kate).
        let short = stem.rsplit('.').next().unwrap_or(stem);
        if entry.names.contains(&want) || stem == want_id || short == want_id {
            matches.push(entry.path);
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err("open_not_found: no installed app by that name".into()),
        n => Err(format!("open_not_found: {n} installed apps match that name")),
    }
}

fn is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("kde")))
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

/// Launch the one installed app matching `name`. Returns `observed.via =
/// "noop"`: the next frame shows the result. Matches core's `Launcher` type.
pub fn open_app(name: &str) -> Result<&'static str, String> {
    let path = find_desktop(name, &data_dirs())?;
    let mut cmd = if is_kde() && on_path("kioclient") {
        let mut c = Command::new("kioclient");
        c.arg("exec").arg(&path);
        c
    } else if on_path("gtk-launch") {
        let full = path.to_string_lossy();
        let id = full.rsplit_once("/applications/").map(|(_, rel)| rel.replace('/', "-")).unwrap_or_default();
        let mut c = Command::new("gtk-launch");
        c.arg(id);
        c
    } else {
        return Err("bad_command: open needs kioclient or gtk-launch".into());
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("bad_command: launcher failed: {e}"))?;
    // Reap the launcher helper without blocking the session.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("noop")
}

#[allow(dead_code)]
const _LAUNCHER_TYPE: fn(&str) -> Result<&'static str, String> = open_app;
