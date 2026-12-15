//! Live check of the portal capture (KDE Plasma Wayland). Run it on a test
//! machine, never on someone's working desktop: it starts a real screen cast.
//!
//!   cargo run --example capture_probe -- --monitor
//!   cargo run --example capture_probe -- --private kate
//!
//! Options: `--non-interactive` (fail instead of showing KDE's picker; proves
//! the stored restore token works), `--out DIR` (default /tmp), `--display N`.
//! Writes one JPEG and prints its dimensions.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = run() {
        eprintln!("capture_probe: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("capture_probe runs on Linux only");
}

#[cfg(target_os = "linux")]
fn run() -> Result<(), String> {
    use freefall_client_core::backend::Capture;
    use freefall_client_core::privacy::{CaptureScope, plan_capture};
    use freefall_linux::capture::{self, PortalCaptureConfig, PrivateTarget};
    use std::time::Instant;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut private: Option<String> = None;
    let mut interactive = true;
    let mut out = std::path::PathBuf::from("/tmp");
    let mut display = 1u32;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--monitor" => private = None,
            "--private" => {
                i += 1;
                private = Some(args.get(i).ok_or("--private needs an app name")?.clone());
            }
            "--non-interactive" => interactive = false,
            "--out" => {
                i += 1;
                out = args.get(i).ok_or("--out needs a directory")?.into();
            }
            "--display" => {
                i += 1;
                display = args.get(i).and_then(|s| s.parse().ok()).ok_or("--display needs a number")?;
            }
            other => return Err(format!("unknown option {other}")),
        }
        i += 1;
    }

    let target = match &private {
        Some(app) => {
            let binding = capture::find_target(app)?;
            println!("target: {app} pid={} start_time={}", binding.pid, binding.start_time);
            Some(PrivateTarget { binding, app: app.clone() })
        }
        None => None,
    };
    let mut cfg = PortalCaptureConfig::new(target.clone());
    cfg.interactive = interactive;
    let t0 = Instant::now();
    let mut cap = capture::open(cfg)?;
    let r = cap.report().clone();
    println!(
        "portal: source={} used_token={} start_took_ms={} open_ms={} interactive={interactive}",
        r.source,
        r.used_token,
        r.start_took.as_millis(),
        t0.elapsed().as_millis()
    );
    for s in &r.streams {
        println!("stream: node={} position={:?} size={:?} type={:?}", s.node_id, s.position, s.size, s.source_type);
    }
    for d in cap.displays() {
        println!("display {}: origin={:?} size={}x{} scale={:.3}", d.id, d.origin, d.width_pt, d.height_pt, d.scale);
    }
    println!("buffer sizes: {:?}", r.buffer_sizes);
    println!("screen names: {:?}", cap.screen_names());
    println!("token file: {}", r.token_file.display());

    let bounds = cap.display_bounds(display).ok_or(format!("no display {display}"))?;
    let scope = match &target {
        Some(t) => CaptureScope::Private { display, binding: t.binding, name: t.app.clone() },
        None => CaptureScope::FullScreen { display },
    };
    let windows = cap.windows();
    for w in &windows {
        println!("target window: rect={:?} on_screen={}", w.rect, w.on_screen);
    }
    let plan = plan_capture(&scope, bounds, &windows).map_err(|e| format!("plan_capture refused: {e:?}"))?;
    println!("plan: region={:?} keep={:?}", plan.region, plan.keep);
    let t1 = Instant::now();
    let frame = cap.grab(display, &plan)?;
    let path = out.join(format!(
        "freefall-capture-{}.jpg",
        match &private {
            Some(a) => format!("private-{a}"),
            None => format!("monitor-{display}"),
        }
    ));
    std::fs::write(&path, &frame.jpeg).map_err(|e| format!("write {}: {e}", path.display()))?;
    let hdr = capture::encode::jpeg_dimensions(&frame.jpeg);
    println!(
        "frame: {}x{} (jpeg header {:?}) {} bytes owner={:?} grab_ms={} -> {}",
        frame.width,
        frame.height,
        hdr,
        frame.jpeg.len(),
        frame.owner,
        t1.elapsed().as_millis(),
        path.display()
    );
    Ok(())
}
