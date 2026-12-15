//! Live check of drive-mode input through the RemoteDesktop portal.
//!
//! It posts REAL system input. Run it only on a test machine (monster),
//! never on a desktop someone is working at:
//!
//! ```text
//! FREEFALL_INPUT_PROBE=yes cargo run --example input_probe -- [--text T] [--extra T] [--click] [--save]
//! ```
//!
//! Opens a scratch Kate document itself, starts a portal session (KDE asks
//! once; the restore token is kept in $XDG_STATE_HOME/freefall), moves to the
//! centre of display 1, types `freefall ğüşıöç`, presses ctrl+a. `--extra`
//! types more text on a second line first (e.g. an emoji), `--click` clicks
//! at the centre before typing, `--save` presses ctrl+s at the end and prints
//! the saved file.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = run() {
        eprintln!("input_probe: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("input_probe runs on Linux only");
}

#[cfg(target_os = "linux")]
fn run() -> Result<(), String> {
    use std::time::Duration;

    use freefall_client_core::backend::Input;
    use freefall_client_core::lines::Button;
    use freefall_client_core::plan::PlannedEvent as E;
    use freefall_client_core::protocol::Mode;
    use freefall_linux::input::portal_rd::PortalSession;
    use freefall_linux::input::{DriveBackend, LinuxInput, default_token_dir};

    if std::env::var("FREEFALL_INPUT_PROBE").as_deref() != Ok("yes") {
        return Err("this posts real input; set FREEFALL_INPUT_PROBE=yes on a test machine only".into());
    }
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_lowercase();
    if host.contains("msi") {
        return Err(format!("refusing to inject on {host}: msi is the owner's desktop"));
    }
    let mut text = "freefall ğüşıöç".to_string();
    let mut extra = None;
    let (mut click, mut save) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--text" => text = args.next().ok_or("--text needs a value")?,
            "--extra" => extra = Some(args.next().ok_or("--extra needs a value")?),
            "--click" => click = true,
            "--save" => save = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }

    let file = std::env::temp_dir().join(format!("freefall-input-probe-{}.txt", std::process::id()));
    std::fs::write(&file, "").map_err(|e| e.to_string())?;
    let kate = std::process::Command::new("kate")
        .arg("-n")
        .arg(&file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("kate: {e}"))?;
    println!("scratch document {} (kate pid {})", file.display(), kate.id());
    std::thread::sleep(Duration::from_secs(4));

    let t0 = std::time::Instant::now();
    let session = PortalSession::start(&default_token_dir()?, true)?;
    println!("portal session started in {:.1}s; streams {:?}", t0.elapsed().as_secs_f64(), session.streams());
    let [x, y, w, h] = session.streams()[0].1;
    let centre = (x + w / 2.0, y + h / 2.0);
    let mut input = LinuxInput::with_sink(Mode::Drive, DriveBackend::Portal, Some(Box::new(session)), None);
    println!("input backend {}", input.name());

    let mut batch = vec![E::MouseMove { x: centre.0, y: centre.1 }, E::Sleep { ms: 300 }];
    if click {
        batch.extend([E::MouseDown { button: Button::Left }, E::MouseUp { button: Button::Left }, E::Sleep { ms: 300 }]);
    }
    batch.push(E::Unicode { text: text.clone() });
    if let Some(x) = &extra {
        batch.push(E::Unicode { text: format!("\n{x}") });
    }
    batch.extend([
        E::Sleep { ms: 300 },
        E::KeyDown { key: "ctrl".into() },
        E::KeyDown { key: "a".into() },
        E::KeyUp { key: "a".into() },
        E::KeyUp { key: "ctrl".into() },
    ]);
    let via = input.post(&batch, Mode::Drive, None)?;
    println!("posted {} events at centre {:?}: via {via}", batch.len(), centre);

    if save {
        std::thread::sleep(Duration::from_millis(500));
        let s = vec![
            E::KeyDown { key: "ctrl".into() },
            E::KeyDown { key: "s".into() },
            E::KeyUp { key: "s".into() },
            E::KeyUp { key: "ctrl".into() },
        ];
        input.post(&s, Mode::Drive, None)?;
        std::thread::sleep(Duration::from_millis(1500));
        let saved = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        println!("saved file: {saved:?}");
        println!("matches typed text: {}", saved.trim_end_matches('\n') == {
            let mut t = text.clone();
            if let Some(x) = &extra {
                t.push('\n');
                t.push_str(x);
            }
            t
        });
    }
    // Keep the session open a moment so the last events are delivered.
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}
