//! Live AT-SPI probe for one app (run on the test machine, never on the
//! owner's desktop): prints the target's element table, and optionally
//! presses, focuses or inserts through the real backend.
//!
//! ```text
//! cargo run --example atspi_probe -- kate [--pid PID] [--enable-a11y] [--region x,y,w,h] [--frame w,h]
//!     [--press TITLE] [--focus TITLE] [--insert TEXT --into TITLE|role:ROLE]
//!     [--bg-click X,Y] [--bg-type TEXT] [--bg-return] [--bg-line LINE] [--dump]
//! ```
//!
//! The target is `--pid`, else the newest process whose `/proc/<pid>/comm`
//! equals the app name. Window geometry comes from KWin (`/WindowsRunner` window ids, then
//! `getWindowInfo`); only windows of the target pid are kept. Region and
//! frame default to a 1920x1080 display at scale 1.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("atspi_probe runs on Linux only");
}

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = linux::run() {
        eprintln!("atspi_probe: {e}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;

    use freefall_client_core::backend::{Accessibility, AxAction};
    use freefall_client_core::lines::parse;
    use freefall_client_core::plan::{Mapping, plan};
    use freefall_client_core::privacy::{ProcessProbe, TargetBinding, element_table};
    use freefall_client_core::protocol::AxElement;
    use freefall_linux::atspi::{self, WindowGeometry};
    use freefall_linux::proc::ProcProbe;
    use zbus::blocking::Connection;
    use zbus::zvariant::OwnedValue;

    /// KWin frame geometry of the target's visible windows on the current desktop.
    struct KwinProbe;

    impl WindowGeometry for KwinProbe {
        fn target_windows(&self, target: TargetBinding) -> Vec<[f64; 4]> {
            kwin_windows(target.pid).unwrap_or_else(|e| {
                eprintln!("kwin: {e}");
                Vec::new()
            })
        }
    }

    type Info = HashMap<String, OwnedValue>;

    fn num(i: &Info, k: &str) -> Option<f64> {
        let v = i.get(k)?;
        f64::try_from(v).ok().or_else(|| i32::try_from(v).ok().map(f64::from))
    }

    fn kwin_windows(pid: u32) -> Result<Vec<[f64; 4]>, String> {
        let s = Connection::session().map_err(|e| e.to_string())?;
        type Match = (String, String, String, i32, f64, HashMap<String, OwnedValue>);
        let matches: Vec<Match> = s
            .call_method(Some("org.kde.KWin"), "/WindowsRunner", Some("org.kde.krunner1"), "Match", &(""))
            .and_then(|r| r.body().deserialize())
            .map_err(|e| format!("WindowsRunner.Match: {e}"))?;
        let current: String = s
            .call_method(Some("org.kde.KWin"), "/VirtualDesktopManager", Some("org.freedesktop.DBus.Properties"), "Get", &("org.kde.KWin.VirtualDesktopManager", "current"))
            .and_then(|r| r.body().deserialize::<OwnedValue>())
            .ok()
            .and_then(|v| String::try_from(v).ok())
            .unwrap_or_default();
        let mut uuids: Vec<String> = matches.into_iter().filter_map(|m| m.0.strip_prefix("0_").map(str::to_string)).collect();
        uuids.dedup();
        uuids.sort();
        uuids.dedup();
        let mut out = Vec::new();
        for u in uuids {
            let info: Info = match s
                .call_method(Some("org.kde.KWin"), "/KWin", Some("org.kde.KWin"), "getWindowInfo", &(u.as_str()))
                .and_then(|r| r.body().deserialize())
            {
                Ok(i) => i,
                Err(_) => continue,
            };
            if num(&info, "pid").map(|p| p as u32) != Some(pid) {
                continue; // another app: dropped unread
            }
            let minimized = info.get("minimized").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
            let desktops: Vec<String> = info.get("desktops").and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
            let on_desktop = desktops.is_empty() || current.is_empty() || desktops.contains(&current);
            if minimized || !on_desktop {
                continue;
            }
            if let (Some(x), Some(y), Some(w), Some(h)) = (num(&info, "x"), num(&info, "y"), num(&info, "width"), num(&info, "height")) {
                out.push([x, y, w, h]);
            }
        }
        Ok(out)
    }

    fn newest_pid(comm: &str) -> Option<u32> {
        let probe = ProcProbe;
        std::fs::read_dir("/proc")
            .ok()?
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == comm))
            .max_by_key(|p| probe.start_time(*p).unwrap_or(0))
    }

    fn floats(s: &str) -> Result<Vec<f64>, String> {
        s.split(',').map(|v| v.trim().parse::<f64>().map_err(|e| format!("{s}: {e}"))).collect()
    }

    fn print_table(table: &[AxElement]) {
        for e in table {
            println!(
                "#{:<3} {:<9} {:<32} {:<20} [{:>5},{:>5},{:>5},{:>5}]{}{}",
                e.n.unwrap_or(0),
                e.role,
                format!("{:?}", e.title.clone().unwrap_or_default()),
                format!("{:?}", e.label.clone().unwrap_or_default()),
                e.x,
                e.y,
                e.w,
                e.h,
                if e.enabled == Some(false) { " disabled" } else { "" },
                e.value.as_ref().map(|v| format!(" value={:?}", v.chars().take(40).collect::<String>())).unwrap_or_default(),
            );
        }
    }

    fn pick<'a>(table: &'a [AxElement], sel: &str) -> Result<&'a AxElement, String> {
        let hit = |e: &&AxElement| match sel.strip_prefix("role:") {
            Some(r) => e.role == r,
            None => e.title.as_deref() == Some(sel) || e.label.as_deref() == Some(sel),
        };
        table.iter().find(hit).ok_or_else(|| format!("no element {sel:?} in the table"))
    }

    pub fn run() -> Result<(), String> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let app = args.first().ok_or("usage: atspi_probe <app> [options]")?.clone();
        let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
        let flag = |k: &str| args.iter().any(|a| a == k);
        if flag("--enable-a11y") {
            atspi::enable_a11y()?;
            println!("a11y: enabled");
        }
        let region: [f64; 4] = floats(&opt("--region").unwrap_or("0,0,1920,1080".into()))?.try_into().map_err(|_| "--region x,y,w,h")?;
        let frame: Vec<f64> = floats(&opt("--frame").unwrap_or("1920,1080".into()))?;
        let frame = [*frame.first().ok_or("--frame w,h")? as u32, *frame.get(1).ok_or("--frame w,h")? as u32];
        let pid = match opt("--pid") {
            Some(p) => p.parse::<u32>().map_err(|e| format!("--pid: {e}"))?,
            None => newest_pid(&app).ok_or(format!("no process named {app}"))?,
        };
        let target = TargetBinding { pid, start_time: ProcProbe.start_time(pid).ok_or("no start time")? };
        println!("target: {app} pid={pid} start={}", target.start_time);
        println!("windows: {:?}", KwinProbe.target_windows(target));

        let mut ax = atspi::connect(Box::new(KwinProbe), Box::new(ProcProbe))?;
        if flag("--dump") {
            for l in ax.dump(target)? {
                println!("{l}");
            }
        }
        let t0 = std::time::Instant::now();
        let tree = ax.tree(target, region, frame)?;
        let walk_ms = t0.elapsed().as_millis();
        let (table, truncated) = element_table(&tree, target, frame);
        println!("tree: {} toplevel(s), {} elements, truncated={truncated}, {walk_ms} ms", tree.len(), table.len());
        print_table(&table);

        // Each --press re-reads the table, so a press can open a menu and the
        // next one press an item in it.
        let presses: Vec<String> = args.windows(2).filter(|w| w[0] == "--press").map(|w| w[1].clone()).collect();
        for sel in presses {
            let tree = ax.tree(target, region, frame)?;
            let (now, _) = element_table(&tree, target, frame);
            let el = pick(&now, &sel)?.clone();
            println!("press {sel:?} at [{},{},{},{}] -> {:?}", el.x, el.y, el.w, el.h, ax.act(target, &el, &AxAction::Press));
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
        if let Some(sel) = opt("--focus") {
            let el = pick(&table, &sel)?.clone();
            ax.tree(target, region, frame)?;
            println!("focus {sel:?} -> {:?}", ax.act(target, &el, &AxAction::Focus));
        }
        if let Some(text) = opt("--insert") {
            let sel = opt("--into").ok_or("--insert needs --into")?;
            let el = pick(&table, &sel)?.clone();
            ax.tree(target, region, frame)?;
            println!("insert into {sel:?} -> {:?}", ax.act(target, &el, &AxAction::Insert(text)));
        }
        let map = Mapping { region, frame };
        let mut bg = ax.background();
        if let Some(p) = opt("--bg-click") {
            let v = floats(&p)?;
            let events = plan(&parse(&format!("click {} {}", v[0] as i64, v[1] as i64))?, &map)?;
            println!("bg click {p} -> {:?}", bg.post_events(&events, target));
        }
        if let Some(text) = opt("--bg-type") {
            let events = plan(&parse(&format!("type {text:?}"))?, &map)?;
            println!("bg type -> {:?}", bg.post_events(&events, target));
        }
        if flag("--bg-return") {
            let events = plan(&parse("press return")?, &map)?;
            println!("bg return -> {:?}", bg.post_events(&events, target));
        }
        if let Some(line) = opt("--bg-line") {
            let events = plan(&parse(&line)?, &map)?;
            println!("bg {line:?} -> {:?}", bg.post_events(&events, target));
        }
        Ok(())
    }
}
