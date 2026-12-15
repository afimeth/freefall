//! The ScreenCast portal session (xdg-desktop-portal, KDE backend), on its
//! own thread with ashpd.
//!
//! CreateSession, SelectSources (MONITOR with multiple = true, or one
//! WINDOW; cursor EMBEDDED; persist_mode 2 plus the stored restore token),
//! Start, then OpenPipeWireRemote. The thread keeps the D-Bus connection,
//! and with it the portal session, alive until the capture is dropped.
//!
//! KDE shows its picker only when there is no valid token. Unattended
//! clients (`interactive = false`) never wait on a dialog: without a token
//! they fail at once, and when Start does not come back quickly with a token
//! (KDE is showing the picker because the token was rejected) the session
//! is closed, which also closes the dialog, and the call fails.

use std::future::Future;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Monitors,
    Window,
}

/// One stream as the portal describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct PortalStream {
    pub node_id: u32,
    /// Logical (compositor) position; None for window streams.
    pub position: Option<(i32, i32)>,
    /// Logical size.
    pub size: Option<(i32, i32)>,
    pub source_type: Option<String>,
}

#[derive(Debug)]
pub enum StartError {
    /// The user cancelled, the portal refused, or (non-interactive) the token
    /// was not accepted: the stored token must be cleared.
    Rejected(String),
    /// Anything else before `Start` ran (no portal yet, D-Bus failure): the
    /// stored token was never used and stays valid.
    Failed(String),
    /// `Start` succeeded (the old token is used up) but the session could not
    /// be finished; `new_token` is the one `Start` returned.
    FailedAfterStart { msg: String, new_token: Option<String> },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Rejected(s) | StartError::Failed(s) | StartError::FailedAfterStart { msg: s, .. } => f.write_str(s),
        }
    }
}

pub struct Started {
    pub session: PortalSession,
    pub streams: Vec<PortalStream>,
    pub fd: OwnedFd,
    pub restore_token: Option<String>,
    /// How long Start took (a restored session returns at once).
    pub start_took: Duration,
}

/// Keeps the portal session open; dropping it closes the session.
pub struct PortalSession {
    stop: mpsc::Sender<()>,
    join: Option<JoinHandle<()>>,
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// How long a non-interactive Start may take before it counts as "KDE is
/// asking the user" (a restored session answers well under a second).
pub const RESTORE_TIMEOUT: Duration = Duration::from_secs(4);
/// How long an interactive Start waits for the user to pick.
pub const PICK_TIMEOUT: Duration = Duration::from_secs(180);

/// A future that completes after `d`, timed by a helper thread (no runtime).
struct Sleep {
    d: Duration,
    done: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
    spawned: bool,
}

fn sleep(d: Duration) -> Sleep {
    Sleep { d, done: Arc::new(AtomicBool::new(false)), waker: Arc::new(Mutex::new(None)), spawned: false }
}

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.done.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
        if !self.spawned {
            self.spawned = true;
            let (d, done, waker) = (self.d, self.done.clone(), self.waker.clone());
            std::thread::spawn(move || {
                std::thread::sleep(d);
                done.store(true, Ordering::SeqCst);
                if let Some(w) = waker.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    w.wake();
                }
            });
        }
        Poll::Pending
    }
}

fn source_name(t: SourceType) -> String {
    match t {
        SourceType::Monitor => "monitor",
        SourceType::Window => "window",
        SourceType::Virtual => "virtual",
    }
    .to_string()
}

fn is_rejection(e: &ashpd::Error) -> bool {
    matches!(e, ashpd::Error::Response(_))
}

/// Open a ScreenCast session. `token` is the stored restore token (already
/// taken from the store); the returned `restore_token` replaces it.
pub fn start(source: Source, token: Option<String>, interactive: bool) -> Result<Started, StartError> {
    let (res_tx, res_rx) = mpsc::channel::<Result<(Vec<PortalStream>, OwnedFd, Option<String>, Duration), StartError>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let join = std::thread::Builder::new()
        .name("freefall-portal".into())
        .spawn(move || {
            futures_lite::future::block_on(async move {
                let proxy = match Screencast::new().await {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = res_tx.send(Err(StartError::Failed(format!(
                            "capture: no ScreenCast portal ({e}); start plasma-xdg-desktop-portal-kde"
                        ))));
                        return;
                    }
                };
                let session = match proxy.create_session(Default::default()).await {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = res_tx.send(Err(StartError::Failed(format!("capture: portal CreateSession: {e}"))));
                        return;
                    }
                };
                let types: Option<_> = Some(match source {
                    Source::Monitors => SourceType::Monitor,
                    Source::Window => SourceType::Window,
                });
                let opts = SelectSourcesOptions::default()
                    .set_sources(types.map(ashpd::enumflags2::BitFlags::from_flag))
                    .set_multiple(source == Source::Monitors)
                    .set_cursor_mode(CursorMode::Embedded)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref());
                let r = match proxy.select_sources(&session, opts).await {
                    Ok(req) => req.response().map_err(|e| (is_rejection(&e), e)),
                    Err(e) => Err((is_rejection(&e), e)),
                };
                if let Err((rej, e)) = r {
                    let msg = format!("capture: portal SelectSources: {e}");
                    let _ = res_tx.send(Err(if rej { StartError::Rejected(msg) } else { StartError::Failed(msg) }));
                    let _ = session.close().await;
                    return;
                }
                let limit = if interactive { PICK_TIMEOUT } else { RESTORE_TIMEOUT };
                let t0 = Instant::now();
                let started = futures_lite::future::or(async { Some(proxy.start(&session, None, Default::default()).await) }, async {
                    sleep(limit).await;
                    None
                })
                .await;
                let took = t0.elapsed();
                let streams = match started {
                    None => {
                        let _ = session.close().await;
                        let why = if interactive {
                            format!("capture: nobody answered the screen-share dialog within {}s", limit.as_secs())
                        } else {
                            "capture needs a one-time approval on this machine (the stored portal token was not accepted); \
                             run once with interactive approval"
                                .to_string()
                        };
                        let _ = res_tx.send(Err(StartError::Rejected(why)));
                        return;
                    }
                    Some(Err(e)) => {
                        let rej = is_rejection(&e);
                        let _ = session.close().await;
                        let msg = format!("capture: portal Start: {e}");
                        let _ = res_tx.send(Err(if rej { StartError::Rejected(msg) } else { StartError::Failed(msg) }));
                        return;
                    }
                    Some(Ok(req)) => match req.response() {
                        Ok(s) => s,
                        Err(e) => {
                            let rej = is_rejection(&e);
                            let _ = session.close().await;
                            let msg = format!("capture: screen sharing was not allowed ({e})");
                            let _ = res_tx.send(Err(if rej { StartError::Rejected(msg) } else { StartError::Failed(msg) }));
                            return;
                        }
                    },
                };
                let list: Vec<PortalStream> = streams
                    .streams()
                    .iter()
                    .map(|s| PortalStream {
                        node_id: s.pipe_wire_node_id(),
                        position: s.position(),
                        size: s.size(),
                        source_type: s.source_type().map(source_name),
                    })
                    .collect();
                let new_token = streams.restore_token().map(str::to_string);
                if list.is_empty() {
                    let _ = session.close().await;
                    let _ = res_tx.send(Err(StartError::FailedAfterStart {
                        msg: "capture: the portal returned no streams".into(),
                        new_token: None,
                    }));
                    return;
                }
                let fd = match proxy.open_pipe_wire_remote(&session, Default::default()).await {
                    Ok(fd) => fd,
                    Err(e) => {
                        let _ = session.close().await;
                        let _ = res_tx.send(Err(StartError::FailedAfterStart {
                            msg: format!("capture: portal OpenPipeWireRemote: {e}"),
                            new_token,
                        }));
                        return;
                    }
                };
                if res_tx.send(Ok((list, fd, new_token, took))).is_err() {
                    let _ = session.close().await;
                    return;
                }
                // Hold the session (and the connection) until the capture is dropped.
                let _ = blocking_recv(stop_rx).await;
                let _ = session.close().await;
            })
        })
        .map_err(|e| StartError::Failed(format!("capture: cannot start the portal thread: {e}")))?;
    let session = PortalSession { stop: stop_tx, join: Some(join) };
    match res_rx.recv() {
        Ok(Ok((streams, fd, restore_token, start_took))) => Ok(Started { session, streams, fd, restore_token, start_took }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(StartError::Failed("capture: the portal thread stopped".into())),
    }
}

/// Wait for the stop message without blocking the executor's other work
/// (zbus runs its own I/O thread, so a plain blocking wait here is fine, but
/// keep it inside the async block so the session and proxy stay alive).
async fn blocking_recv(rx: mpsc::Receiver<()>) -> Result<(), mpsc::RecvError> {
    rx.recv()
}
