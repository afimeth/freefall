//! Optional stop chord through the GlobalShortcuts portal.
//!
//! Deviation from "Esc twice stops everything": on Wayland a client cannot
//! watch keys that go to other apps, and binding plain Esc as a global
//! shortcut would take Esc away from every app. So the portal binds a stop
//! chord instead (preferred `Meta+Esc`; the user can change it in KDE's
//! shortcut settings). Each activation yields the two Escape key-downs that
//! the core's `InputArbiter` turns into its kill-all.

use std::sync::mpsc;
use std::time::Duration;

use freefall_client_core::safety::{UserEvent, UserEventKind};

pub const SHORTCUT_ID: &str = "freefall-stop";
pub const DESCRIPTION: &str = "Stop Freefall (release everything, end the task)";
/// XDG shortcuts-spec trigger for Meta+Esc.
pub const PREFERRED_TRIGGER: &str = "LOGO+Escape";

/// The two user Escape presses (tag 0, inside the 1 s window) that make the
/// core's kill switch fire.
pub fn escape_pair(t: f64) -> [UserEvent; 2] {
    let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
    [esc(t), esc(t + 0.05)]
}

/// A bound stop chord. Poll it from the session loop.
pub struct StopChord {
    rx: mpsc::Receiver<()>,
    pub trigger: String,
}

impl StopChord {
    /// Bind the chord. KDE may show a dialog the first time to confirm it.
    pub fn bind() -> Result<Self, String> {
        let (setup_tx, setup_rx) = mpsc::channel::<Result<String, String>>();
        let (tx, rx) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("freefall-stop-chord".into())
            .spawn(move || futures_lite::future::block_on(chord_thread(setup_tx, tx)))
            .map_err(|e| format!("stop chord thread: {e}"))?;
        match setup_rx.recv_timeout(Duration::from_secs(120)) {
            Ok(Ok(trigger)) => Ok(StopChord { rx, trigger }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("stop chord: no answer from the global shortcuts portal".into()),
        }
    }

    /// The Escape pair if the chord fired since the last poll.
    pub fn poll(&self, now: f64) -> Option<[UserEvent; 2]> {
        let mut fired = false;
        while self.rx.try_recv().is_ok() {
            fired = true;
        }
        fired.then(|| escape_pair(now))
    }
}

async fn chord_thread(setup_tx: mpsc::Sender<Result<String, String>>, tx: mpsc::Sender<()>) {
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use futures_lite::StreamExt;

    let setup = async {
        let err = |what: &'static str| move |e: ashpd::Error| format!("global shortcuts portal: {what}: {e}");
        let gs = GlobalShortcuts::new().await.map_err(err("connect"))?;
        let session = gs.create_session(Default::default()).await.map_err(err("CreateSession"))?;
        let shortcut = NewShortcut::new(SHORTCUT_ID, DESCRIPTION).preferred_trigger(PREFERRED_TRIGGER);
        let bound = gs
            .bind_shortcuts(&session, &[shortcut], None, Default::default())
            .await
            .map_err(err("BindShortcuts"))?
            .response()
            .map_err(err("BindShortcuts"))?;
        let trigger = bound
            .shortcuts()
            .iter()
            .find(|s| s.id() == SHORTCUT_ID)
            .map(|s| s.trigger_description().to_string())
            .ok_or("global shortcuts portal: the stop chord was not bound")?;
        let activated = gs.receive_activated().await.map_err(err("Activated"))?;
        Ok::<_, String>((gs, session, trigger, activated))
    };
    let (_gs, session, trigger, activated) = match setup.await {
        Ok(s) => s,
        Err(e) => {
            let _ = setup_tx.send(Err(e));
            return;
        }
    };
    let _ = setup_tx.send(Ok(trigger));
    let mut activated = std::pin::pin!(activated);
    while let Some(a) = activated.next().await {
        if a.shortcut_id() == SHORTCUT_ID && tx.send(()).is_err() {
            break;
        }
    }
    let _ = session.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::safety::{Decision, InputArbiter};

    #[test]
    fn the_pair_triggers_kill_all() {
        let mut a = InputArbiter::new();
        let [e1, e2] = escape_pair(10.0);
        assert_eq!(a.observe(e1, true), Decision::Interrupt);
        assert_eq!(a.observe(e2, true), Decision::KillAll);
    }
}
