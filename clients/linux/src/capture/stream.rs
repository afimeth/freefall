//! One PipeWire thread per portal session. It connects to the portal's
//! PipeWire remote (the fd from `OpenPipeWireRemote`), opens one stream per
//! portal node, and keeps only the latest buffer of each.
//!
//! The streams offer SHM formats only (BGRx, RGBx, xBGR, xRGB, BGRA, RGBA)
//! with no DMA-BUF modifiers, so KWin falls back to mappable memory and no
//! GL readback is needed. The `process` callback copies the newest buffer
//! into the slot and does nothing else.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use pw::spa::pod::Pod;

use freefall_client_core::backend::CAPTURE_ENDED;

use super::encode::{BYTES_PER_PIXEL, PixelFormat, RawFrame};

#[derive(Debug, Clone, PartialEq)]
pub enum StreamStatus {
    Connecting,
    Paused,
    Streaming,
    Ended(String),
}

#[derive(Debug)]
struct SlotState {
    latest: Option<RawFrame>,
    /// Negotiated buffer size and format.
    size: Option<(u32, u32)>,
    format: Option<PixelFormat>,
    status: StreamStatus,
    /// Last data type seen when a buffer was skipped (for error messages).
    skipped: Option<String>,
}

/// The newest frame of one stream.
#[derive(Debug)]
pub struct Slot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

impl Slot {
    fn new() -> Self {
        Slot {
            state: Mutex::new(SlotState { latest: None, size: None, format: None, status: StreamStatus::Connecting, skipped: None }),
            cv: Condvar::new(),
        }
    }

    fn update(&self, f: impl FnOnce(&mut SlotState)) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut s);
        self.cv.notify_all();
    }

    /// Negotiated buffer size, waiting up to `wait` for it.
    pub fn size(&self, wait: Duration) -> Option<(u32, u32)> {
        let deadline = Instant::now() + wait;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.size.is_none() && !matches!(s.status, StreamStatus::Ended(_)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self.cv.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        s.size
    }

    pub fn status(&self) -> StreamStatus {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).status.clone()
    }

    /// The latest frame. Waits up to `first_wait` when none arrived yet (KWin
    /// sends no buffers while nothing changes, so a later grab reuses the last
    /// one). Fails with [`CAPTURE_ENDED`] when the stream ended and the last
    /// frame is older than `stale_after` (the stream never comes back).
    pub fn latest(&self, first_wait: Duration, stale_after: Duration) -> Result<RawFrame, String> {
        let deadline = Instant::now() + first_wait;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.latest.is_none() && !matches!(s.status, StreamStatus::Ended(_)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self.cv.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        let ended = match &s.status {
            StreamStatus::Ended(why) => Some(why.clone()),
            _ => None,
        };
        match (&s.latest, ended) {
            (Some(f), None) => Ok(f.clone()),
            (Some(f), Some(_)) if f.at.elapsed() <= stale_after => Ok(f.clone()),
            (_, Some(why)) => Err(format!("{CAPTURE_ENDED}: the screen stream ended ({why})")),
            (None, None) => Err(match &s.skipped {
                Some(t) => format!("capture_stale: no usable frame yet (buffers of type {t})"),
                None => "capture_stale: no frame from the screen stream yet".to_string(),
            }),
        }
    }
}

enum Msg {
    Stop,
}

/// The PipeWire thread. Dropping it stops the loop and joins the thread.
pub struct StreamThread {
    stop: pw::channel::Sender<Msg>,
    join: Option<JoinHandle<()>>,
    pub slots: Vec<Arc<Slot>>,
}

impl Drop for StreamThread {
    fn drop(&mut self) {
        let _ = self.stop.send(Msg::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn pixel_format(f: VideoFormat) -> Option<PixelFormat> {
    Some(match f {
        VideoFormat::BGRx => PixelFormat::BGRx,
        VideoFormat::RGBx => PixelFormat::RGBx,
        VideoFormat::xBGR => PixelFormat::xBGR,
        VideoFormat::xRGB => PixelFormat::xRGB,
        VideoFormat::BGRA => PixelFormat::BGRA,
        VideoFormat::RGBA => PixelFormat::RGBA,
        _ => return None,
    })
}

fn enum_format_pod() -> Result<Vec<u8>, String> {
    use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pw::spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::xBGR,
            VideoFormat::xRGB,
            VideoFormat::BGRA,
            VideoFormat::RGBA
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 16384, height: 16384 }
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 30, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 1000, denom: 1 }
        ),
    );
    Ok(pw::spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &pw::spa::pod::Value::Object(obj))
        .map_err(|e| format!("capture: format pod: {e:?}"))?
        .0
        .into_inner())
}

struct UserData {
    slot: Arc<Slot>,
    info: spa::param::video::VideoInfoRaw,
}

/// Copy the newest buffer of `stream` into the slot.
fn on_process(stream: &pw::stream::Stream, ud: &mut UserData) {
    // Drain to the newest buffer; older ones go back to the compositor.
    let mut newest = None;
    while let Some(b) = stream.dequeue_buffer() {
        newest = Some(b);
    }
    let Some(mut buffer) = newest else { return };
    let Some(fmt) = pixel_format(ud.info.format()) else { return };
    let (w, h) = (ud.info.size().width, ud.info.size().height);
    let datas = buffer.datas_mut();
    let Some(d) = datas.first_mut() else { return };
    let dtype = d.type_();
    let (offset, size, stride) = {
        let c = d.chunk();
        (c.offset() as usize, c.size() as usize, c.stride())
    };
    if size == 0 || w == 0 || h == 0 {
        return; // cursor-only or empty buffer
    }
    let stride = if stride > 0 { stride as usize } else { w as usize * BYTES_PER_PIXEL };
    let need = stride * (h as usize - 1) + w as usize * BYTES_PER_PIXEL;
    let Some(bytes) = d.data() else {
        ud.slot.update(|s| s.skipped = Some(format!("{dtype:?}")));
        return;
    };
    let Some(src) = bytes.get(offset..offset + need) else { return };
    let frame = RawFrame { width: w, height: h, stride, format: fmt, data: src.to_vec(), at: Instant::now() };
    ud.slot.update(|s| s.latest = Some(frame));
}

/// Start the PipeWire thread for `nodes` on the portal's remote `fd`.
pub fn spawn(fd: OwnedFd, nodes: Vec<u32>) -> Result<StreamThread, String> {
    let slots: Vec<Arc<Slot>> = nodes.iter().map(|_| Arc::new(Slot::new())).collect();
    let (stop_tx, stop_rx) = pw::channel::channel::<Msg>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let thread_slots = slots.clone();
    let join = std::thread::Builder::new()
        .name("freefall-pipewire".into())
        .spawn(move || {
            let r = run(fd, nodes, thread_slots.clone(), stop_rx, &ready_tx);
            if let Err(e) = r {
                for s in &thread_slots {
                    s.update(|st| st.status = StreamStatus::Ended(e.clone()));
                }
                let _ = ready_tx.send(Err(e));
            }
        })
        .map_err(|e| format!("capture: cannot start the PipeWire thread: {e}"))?;
    let t = StreamThread { stop: stop_tx, join: Some(join), slots };
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(t),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("capture: the PipeWire thread did not start".into()),
    }
}

fn run(
    fd: OwnedFd,
    nodes: Vec<u32>,
    slots: Vec<Arc<Slot>>,
    stop_rx: pw::channel::Receiver<Msg>,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("capture: pipewire main loop: {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("capture: pipewire context: {e}"))?;
    let core = context.connect_fd_rc(fd, None).map_err(|e| format!("capture: pipewire connect: {e}"))?;
    let pod = enum_format_pod()?;

    let mut streams = Vec::new();
    let mut listeners = Vec::new();
    for (node, slot) in nodes.iter().zip(&slots) {
        let props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        };
        let stream = pw::stream::StreamRc::new(core.clone(), "freefall-capture", props)
            .map_err(|e| format!("capture: pipewire stream: {e}"))?;
        let ud = UserData { slot: slot.clone(), info: Default::default() };
        let listener = stream
            .add_local_listener_with_user_data(ud)
            .state_changed(|_, ud, _old, new| {
                let st = match new {
                    pw::stream::StreamState::Streaming => StreamStatus::Streaming,
                    pw::stream::StreamState::Paused => StreamStatus::Paused,
                    pw::stream::StreamState::Connecting => StreamStatus::Connecting,
                    pw::stream::StreamState::Unconnected => StreamStatus::Ended("unconnected".into()),
                    pw::stream::StreamState::Error(e) => StreamStatus::Ended(e),
                };
                ud.slot.update(|s| s.status = st);
            })
            .param_changed(|_, ud, id, param| {
                let Some(param) = param else { return };
                if id != pw::spa::param::ParamType::Format.as_raw() {
                    return;
                }
                if ud.info.parse(param).is_err() {
                    return;
                }
                let size = (ud.info.size().width, ud.info.size().height);
                let fmt = pixel_format(ud.info.format());
                ud.slot.update(|s| {
                    s.size = Some(size);
                    s.format = fmt;
                    s.latest = None;
                });
            })
            .process(on_process)
            .register()
            .map_err(|e| format!("capture: pipewire listener: {e}"))?;
        let mut params = [Pod::from_bytes(&pod).ok_or("capture: bad format pod")?];
        stream
            .connect(
                spa::utils::Direction::Input,
                Some(*node),
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| format!("capture: pipewire stream connect to node {node}: {e}"))?;
        streams.push(stream);
        listeners.push(listener);
    }

    let ml = mainloop.clone();
    let _rx = stop_rx.attach(mainloop.loop_(), move |Msg::Stop| ml.quit());
    let _ = ready.send(Ok(()));
    mainloop.run();
    for s in &streams {
        let _ = s.disconnect();
    }
    for s in &slots {
        s.update(|st| st.status = StreamStatus::Ended("stopped".into()));
    }
    drop(listeners);
    drop(streams);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> RawFrame {
        RawFrame { width: 1, height: 1, stride: 4, format: PixelFormat::BGRx, data: vec![0; 4], at: Instant::now() - Duration::from_millis(50) }
    }

    #[test]
    fn an_ended_stream_is_capture_ended_once_its_last_frame_is_old() {
        let slot = Slot::new();
        assert!(slot.latest(Duration::ZERO, Duration::from_secs(2)).unwrap_err().starts_with("capture_stale: no frame"));
        slot.update(|s| s.latest = Some(frame()));
        assert!(slot.latest(Duration::ZERO, Duration::from_secs(2)).is_ok());
        slot.update(|s| s.status = StreamStatus::Ended("unconnected".into()));
        // Just ended: the last frame is still fresh enough.
        assert!(slot.latest(Duration::ZERO, Duration::from_secs(2)).is_ok());
        let e = slot.latest(Duration::ZERO, Duration::from_millis(10)).unwrap_err();
        assert_eq!(e, "capture_ended: the screen stream ended (unconnected)");
        assert!(freefall_client_core::fleet::is_fatal(&e));
    }
}
