//! Android input: `PlannedEvent` to gestures, scrcpy control or adb fallback,
//! and the safe entry points shared with the accessibility backend.

// `feature = "test-stub"` is optional and only used by test builds; the
// manifest is owned elsewhere, so allow the cfg check here.
#![allow(unexpected_cfgs)]

#[cfg(any(test, feature = "test-stub", debug_assertions))]
use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

use crate::device::Device;
use crate::keys::{self, Key};
use crate::safety::{self, Action};
use crate::scrcpy::{self, ControlMessage};

const SWIPE_MS: u64 = 300;
const LONG_PRESS_MS: u64 = 600;
const DOUBLE_TAP_MS: u64 = 80;
const MOVE_INTERVAL_MS: u64 = 16;
const SCROLL_PX_PER_STEP: i64 = 40;
const MAX_SCROLL_STEPS: i64 = 1000;
const FALLBACK_SCROLL_PX: i32 = 300;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub enum Gesture {
    Tap { x: i32, y: i32, long: bool },
    Swipe { from: (i32, i32), to: (i32, i32), ms: u64 },
    Scroll { x: i32, y: i32, dx: i64, dy: i64 },
    KeyDown { key: String },
    KeyUp { key: String },
    Text(String),
    Sleep(u64),
}

fn round_i32(v: f64) -> i32 {
    v.round() as i32
}

fn near(a: (i32, i32), b: (i32, i32)) -> bool {
    let dx = i64::from(a.0) - i64::from(b.0);
    let dy = i64::from(a.1) - i64::from(b.1);
    dx * dx + dy * dy <= 100
}

/// Translate core's neutral pointer/keyboard events into Android gestures.
pub fn plan_gestures(events: &[PlannedEvent]) -> Result<Vec<Gesture>, String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Btn {
        Left,
        Right,
    }
    let mut out = Vec::new();
    let mut last_pos: Option<(f64, f64)> = None;
    let mut down: Option<(Btn, (f64, f64))> = None;

    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                last_pos = Some((*x, *y));
            }
            PlannedEvent::MouseDown { button } => {
                let pos = last_pos.unwrap_or((0.0, 0.0));
                match button {
                    Button::Left => down = Some((Btn::Left, pos)),
                    Button::Right => down = Some((Btn::Right, pos)),
                    Button::Middle => return Err("unsupported_on_android".into()),
                }
            }
            PlannedEvent::MouseUp { button } => {
                let (kind, start) = down.take().unwrap_or_else(|| {
                    let pos = last_pos.unwrap_or((0.0, 0.0));
                    let k = if *button == Button::Right { Btn::Right } else { Btn::Left };
                    (k, pos)
                });
                if *button == Button::Middle {
                    return Err("unsupported_on_android".into());
                }
                let end = last_pos.unwrap_or(start);
                let from = (round_i32(start.0), round_i32(start.1));
                let to = (round_i32(end.0), round_i32(end.1));
                if kind == Btn::Right || *button == Button::Right {
                    out.push(Gesture::Tap { x: from.0, y: from.1, long: true });
                } else if near(from, to) {
                    out.push(Gesture::Tap { x: to.0, y: to.1, long: false });
                } else {
                    out.push(Gesture::Swipe { from, to, ms: SWIPE_MS });
                }
            }
            PlannedEvent::Scroll { dx, dy } => {
                let (x, y) = last_pos.unwrap_or((0.0, 0.0));
                out.push(Gesture::Scroll { x: round_i32(x), y: round_i32(y), dx: *dx, dy: *dy });
            }
            PlannedEvent::KeyDown { key } => out.push(Gesture::KeyDown { key: key.clone() }),
            PlannedEvent::KeyUp { key } => out.push(Gesture::KeyUp { key: key.clone() }),
            PlannedEvent::Unicode { text } => out.push(Gesture::Text(text.clone())),
            PlannedEvent::Sleep { ms } => out.push(Gesture::Sleep(*ms)),
        }
    }
    Ok(out)
}

fn screen_size(dev: &Device) -> Result<(u16, u16), String> {
    let size = dev.shared.lock().unwrap_or_else(|e| e.into_inner()).size;
    if size.0 == 0 || size.1 == 0 {
        return Err("bad_command: screen size unknown".into());
    }
    let w = u16::try_from(size.0).map_err(|_| "bad_command: screen too wide".to_string())?;
    let h = u16::try_from(size.1).map_err(|_| "bad_command: screen too tall".to_string())?;
    Ok((w, h))
}

fn adb_shell(dev: &Device, cmd: &str) -> Result<(), String> {
    dev.adb.shell(cmd, COMMAND_TIMEOUT).map(|_| ())
}

fn adb_keyevent(dev: &Device, code: u32) -> Result<(), String> {
    adb_shell(dev, &format!("input keyevent {code}"))
}

fn adb_tap(dev: &Device, x: i32, y: i32, long: bool) -> Result<(), String> {
    if long {
        adb_shell(dev, &format!("input swipe {x} {y} {x} {y} {LONG_PRESS_MS}"))
    } else {
        adb_shell(dev, &format!("input tap {x} {y}"))
    }
}

fn adb_swipe(dev: &Device, from: (i32, i32), to: (i32, i32), ms: u64) -> Result<(), String> {
    adb_shell(dev, &format!("input swipe {} {} {} {} {}", from.0, from.1, to.0, to.1, ms.max(1)))
}

fn inject_tap(dev: &Device, x: i32, y: i32, long: bool) -> Result<&'static str, String> {
    if scrcpy::is_fallback(dev) {
        adb_tap(dev, x, y, long)?;
        return Ok("adb-input");
    }
    let (w, h) = screen_size(dev)?;
    let down = scrcpy::touch_message(scrcpy::ACTION_DOWN, x, y, w, h);
    if !scrcpy::send(dev, &down)? {
        adb_tap(dev, x, y, long)?;
        return Ok("adb-input");
    }
    if long {
        std::thread::sleep(Duration::from_millis(LONG_PRESS_MS));
    }
    let up = scrcpy::touch_message(scrcpy::ACTION_UP, x, y, w, h);
    if !scrcpy::send(dev, &up)? {
        adb_tap(dev, x, y, long)?;
        return Ok("adb-input");
    }
    Ok("scrcpy")
}

fn inject_swipe(dev: &Device, from: (i32, i32), to: (i32, i32), ms: u64) -> Result<&'static str, String> {
    if scrcpy::is_fallback(dev) {
        adb_swipe(dev, from, to, ms)?;
        return Ok("adb-input");
    }
    let (w, h) = screen_size(dev)?;
    let down = scrcpy::touch_message(scrcpy::ACTION_DOWN, from.0, from.1, w, h);
    if !scrcpy::send(dev, &down)? {
        adb_swipe(dev, from, to, ms)?;
        return Ok("adb-input");
    }
    let duration = ms.max(1);
    let steps = duration.div_ceil(MOVE_INTERVAL_MS).max(1);
    let per = Duration::from_millis((duration / steps).max(1));
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let x = round_i32(from.0 as f64 + (to.0 as f64 - from.0 as f64) * t);
        let y = round_i32(from.1 as f64 + (to.1 as f64 - from.1 as f64) * t);
        let mv = scrcpy::touch_message(scrcpy::ACTION_MOVE, x, y, w, h);
        if !scrcpy::send(dev, &mv)? {
            adb_swipe(dev, from, to, ms)?;
            return Ok("adb-input");
        }
        std::thread::sleep(per);
    }
    let up = scrcpy::touch_message(scrcpy::ACTION_UP, to.0, to.1, w, h);
    if !scrcpy::send(dev, &up)? {
        adb_swipe(dev, from, to, ms)?;
        return Ok("adb-input");
    }
    Ok("scrcpy")
}

fn adb_keyevent_meta(dev: &Device, code: u32, meta: u32) -> Result<(), String> {
    if meta != 0 {
        return Err("unsupported_on_android".into());
    }
    adb_keyevent(dev, code)
}

fn inject_key_press(dev: &Device, keycode: u32, meta: u32) -> Result<&'static str, String> {
    if scrcpy::is_fallback(dev) {
        adb_keyevent_meta(dev, keycode, meta)?;
        return Ok("adb-input");
    }
    let down = scrcpy::keycode_message(scrcpy::ACTION_DOWN, keycode, 0, meta);
    if !scrcpy::send(dev, &down)? {
        adb_keyevent_meta(dev, keycode, meta)?;
        return Ok("adb-input");
    }
    let up = scrcpy::keycode_message(scrcpy::ACTION_UP, keycode, 0, meta);
    if !scrcpy::send(dev, &up)? {
        adb_keyevent_meta(dev, keycode, meta)?;
        return Ok("adb-input");
    }
    Ok("scrcpy")
}

/// Quote one argument for the device shell (single-quote escaping).
pub fn shell_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Printable ASCII, the only text INJECT_TEXT (and adb input text) can send.
pub fn printable_ascii(text: &str) -> bool {
    text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// The shell argument for `input text`: spaces become `%s` and metacharacters
/// are single-quoted.
pub fn adb_input_text_arg(text: &str) -> Result<String, String> {
    if !printable_ascii(text) {
        return Err("text_unsupported".into());
    }
    let escaped: String = text.chars().map(|c| if c == ' ' { "%s".to_string() } else { c.to_string() }).collect();
    Ok(shell_quote(&escaped))
}

fn inject_text(dev: &Device, text: &str) -> Result<&'static str, String> {
    if text.is_empty() {
        return Ok(if scrcpy::is_fallback(dev) { "adb-input" } else { "scrcpy" });
    }
    if scrcpy::is_fallback(dev) {
        let arg = adb_input_text_arg(text)?;
        adb_shell(dev, &format!("input text {arg}"))?;
        return Ok("adb-input");
    }
    if printable_ascii(text) {
        let bytes = text.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            let end = (offset + scrcpy::MAX_TEXT_BYTES).min(bytes.len());
            let chunk = &text[offset..end];
            let msg = ControlMessage::Text(chunk.to_string());
            if !scrcpy::send(dev, &msg)? {
                let remaining = &text[offset..];
                let arg = adb_input_text_arg(remaining)?;
                adb_shell(dev, &format!("input text {arg}"))?;
                return Ok("adb-input");
            }
            offset = end;
        }
        Ok("scrcpy")
    } else {
        let seq = scrcpy::next_clipboard_sequence(dev);
        let msg = scrcpy::clipboard_message(seq, text);
        if scrcpy::send(dev, &msg)? {
            Ok("scrcpy")
        } else {
            Err("text_unsupported".into())
        }
    }
}

/// Pixels per wheel step, matching Linux `scroll_steps`: 40 px per line.
/// A non-zero delta moves at least one step and more than 1000 steps is an
/// error.
pub fn scroll_steps(px: i64) -> Result<i64, String> {
    if px == 0 {
        return Ok(0);
    }
    let steps = (px as f64 / SCROLL_PX_PER_STEP as f64).round() as i64;
    let steps = if steps == 0 { px.signum() } else { steps };
    if !(-MAX_SCROLL_STEPS..=MAX_SCROLL_STEPS).contains(&steps) {
        return Err("bad_command: scroll distance too large".into());
    }
    Ok(steps)
}

fn adb_scroll(dev: &Device, x: i32, y: i32, nx: i64, ny: i64) -> Result<(), String> {
    let (sw, sh) = dev.shared.lock().unwrap_or_else(|e| e.into_inner()).size;
    let (cw, ch) = (if sw > 0 { sw as i32 } else { 2000 }, if sh > 0 { sh as i32 } else { 2000 });
    for _ in 0..nx.abs() {
        let dir: i32 = nx.signum() as i32;
        let end_x = (x - dir * FALLBACK_SCROLL_PX).clamp(0, cw - 1);
        adb_swipe(dev, (x, y), (end_x, y), 200)?;
    }
    for _ in 0..ny.abs() {
        let dir: i32 = ny.signum() as i32;
        let end_y = (y - dir * FALLBACK_SCROLL_PX).clamp(0, ch - 1);
        adb_swipe(dev, (x, y), (x, end_y), 200)?;
    }
    Ok(())
}

fn scrcpy_scroll_event(x: i32, y: i32, w: u16, h: u16, h_steps: i64, v_steps: i64) -> ControlMessage {
    // Positive v_steps means scroll down; Android's positive AXIS_VSCROLL
    // scrolls up, so the wire value is negated. Horizontal positive means
    // scroll right.
    scrcpy::scroll_message(x, y, w, h, scrcpy::scroll_fixed(h_steps), scrcpy::scroll_fixed(-v_steps))
}

fn inject_scroll(dev: &Device, x: i32, y: i32, dx: i64, dy: i64) -> Result<&'static str, String> {
    let nx = scroll_steps(dx)?;
    let ny = scroll_steps(dy)?;
    if nx == 0 && ny == 0 {
        return Ok(if scrcpy::is_fallback(dev) { "adb-input" } else { "scrcpy" });
    }
    if scrcpy::is_fallback(dev) {
        adb_scroll(dev, x, y, nx, ny)?;
        return Ok("adb-input");
    }
    let (w, h) = screen_size(dev)?;
    let mut rem_x = nx;
    while rem_x != 0 {
        let chunk = rem_x.clamp(-scrcpy::SCROLL_UNITS_PER_EVENT, scrcpy::SCROLL_UNITS_PER_EVENT);
        let msg = scrcpy_scroll_event(x, y, w, h, chunk, 0);
        if !scrcpy::send(dev, &msg)? {
            adb_scroll(dev, x, y, rem_x, ny)?;
            return Ok("adb-input");
        }
        rem_x -= chunk;
    }
    let mut rem_y = ny;
    while rem_y != 0 {
        let chunk = rem_y.clamp(-scrcpy::SCROLL_UNITS_PER_EVENT, scrcpy::SCROLL_UNITS_PER_EVENT);
        let msg = scrcpy_scroll_event(x, y, w, h, 0, chunk);
        if !scrcpy::send(dev, &msg)? {
            adb_scroll(dev, x, y, 0, rem_y)?;
            return Ok("adb-input");
        }
        rem_y -= chunk;
    }
    Ok("scrcpy")
}

/// One call made through the safe input entry points (tests only).
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputCall {
    Tap {
        x: i32,
        y: i32,
        node: Option<crate::device::UiNode>,
    },
    Text {
        text: String,
    },
}

/// A recorded call and when it happened (tests only).
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCall {
    pub call: InputCall,
    pub at: Instant,
}

#[cfg(any(test, feature = "test-stub", debug_assertions))]
thread_local! {
    static TEST_STUB: RefCell<bool> = const { RefCell::new(false) };
    static TEST_CALLS: RefCell<Vec<RecordedCall>> = const { RefCell::new(Vec::new()) };
    static NEXT_TAP_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    static NEXT_TEXT_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Let this thread's `safe_tap`/`safe_text` record calls and return without
/// touching a device (accessibility tests). Only test/debug builds compile
/// this bypass; release binaries have no path that skips `safety::check`.
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
pub fn enable_test_stub() {
    TEST_STUB.with(|stub| *stub.borrow_mut() = true);
}

#[cfg(any(test, feature = "test-stub", debug_assertions))]
fn test_stub_enabled() -> bool {
    TEST_STUB.with(|stub| *stub.borrow())
}

#[cfg(any(test, feature = "test-stub", debug_assertions))]
fn record_test_call(call: InputCall) {
    TEST_CALLS.with(|calls| calls.borrow_mut().push(RecordedCall { call, at: Instant::now() }));
}

/// Take and clear the calls recorded on this thread.
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
pub fn take_calls() -> Vec<RecordedCall> {
    TEST_CALLS.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
}

/// Make the next stubbed `safe_tap` on this thread return `err`.
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
pub fn fail_next_tap(err: &str) {
    NEXT_TAP_ERROR.with(|e| *e.borrow_mut() = Some(err.to_string()));
}

/// Make the next stubbed `safe_text` on this thread return `err`.
#[doc(hidden)]
#[cfg(any(test, feature = "test-stub", debug_assertions))]
pub fn fail_next_text(err: &str) {
    NEXT_TEXT_ERROR.with(|e| *e.borrow_mut() = Some(err.to_string()));
}

/// Tap at device pixels after every safety check.
pub fn safe_tap(dev: &Device, x: i32, y: i32, node: Option<&crate::device::UiNode>) -> Result<&'static str, String> {
    #[cfg(any(test, feature = "test-stub", debug_assertions))]
    if test_stub_enabled() {
        record_test_call(InputCall::Tap { x, y, node: node.cloned() });
        if let Some(err) = NEXT_TAP_ERROR.with(|e| e.borrow_mut().take()) {
            return Err(err);
        }
        return Ok("tap");
    }
    safety::check(dev, &Action::Tap { x, y, node })?;
    inject_tap(dev, x, y, false)
}

/// Swipe between device pixels after every safety check.
pub fn safe_swipe(dev: &Device, from: (i32, i32), to: (i32, i32), ms: u64) -> Result<&'static str, String> {
    safety::check(dev, &Action::Swipe { from, to })?;
    inject_swipe(dev, from, to, ms)
}

/// Key event after every safety check.
pub fn safe_key(dev: &Device, keycode: u32, meta: u32) -> Result<&'static str, String> {
    safety::check(dev, &Action::Key { code: keycode })?;
    inject_key_press(dev, keycode, meta)
}

/// Text after every safety check.
pub fn safe_text(dev: &Device, text: &str) -> Result<&'static str, String> {
    #[cfg(any(test, feature = "test-stub", debug_assertions))]
    if test_stub_enabled() {
        record_test_call(InputCall::Text { text: text.to_string() });
        if let Some(err) = NEXT_TEXT_ERROR.with(|e| e.borrow_mut().take()) {
            return Err(err);
        }
        return Ok("text");
    }
    safety::check(dev, &Action::Text { len: text.chars().count() })?;
    inject_text(dev, text)
}

/// The `Input` backend for one device.
pub struct AndroidInput {
    dev: Arc<Device>,
    held_meta: u32,
}

impl AndroidInput {
    pub fn new(dev: Arc<Device>) -> Self {
        AndroidInput { dev, held_meta: 0 }
    }

    pub fn device(&self) -> &Device {
        &self.dev
    }
}

impl Input for AndroidInput {
    fn name(&self) -> &'static str {
        "scrcpy"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        _target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if mode == Mode::DryRun {
            return Err("bad_command: dry-run reaches no input backend".into());
        }
        let gestures = plan_gestures(events)?;
        let dev_arc = self.dev.clone();
        let dev = dev_arc.as_ref();
        let mut used_adb = false;
        let mut last_tap: Option<(Instant, (i32, i32))> = None;

        for g in gestures {
            let v: &'static str = match g {
                Gesture::Tap { x, y, long } => {
                    let want = Duration::from_millis(DOUBLE_TAP_MS);
                    let paired = !long
                        && last_tap.is_some_and(|(at, pos)| near(pos, (x, y)) && at.elapsed() < want);
                    if paired {
                        // The second tap of a same-spot pair runs within 80 ms
                        // of the first, before the first tap's effect can be
                        // captured, so skip only the screencap compare. Policy,
                        // keyguard, compose guard, deny labels and a fresh focus
                        // check still run before injecting.
                        let at = last_tap.map(|(at, _)| at).unwrap_or_else(Instant::now);
                        let elapsed = at.elapsed();
                        if elapsed < want {
                            std::thread::sleep(want - elapsed);
                        }
                        safety::check_repeat_tap(dev, x, y)?;
                        let v = inject_tap(dev, x, y, false)?;
                        last_tap = Some((Instant::now(), (x, y)));
                        v
                    } else {
                        let v = if long {
                            safety::check(dev, &Action::Tap { x, y, node: None })?;
                            inject_tap(dev, x, y, true)?
                        } else {
                            safe_tap(dev, x, y, None)?
                        };
                        last_tap = if long { None } else { Some((Instant::now(), (x, y))) };
                        v
                    }
                }
                Gesture::Swipe { from, to, ms } => {
                    last_tap = None;
                    safe_swipe(dev, from, to, ms)?
                }
                Gesture::Scroll { x, y, dx, dy } => {
                    last_tap = None;
                    safety::check(dev, &Action::Swipe { from: (x, y), to: (x, y) })?;
                    inject_scroll(dev, x, y, dx, dy)?
                }
                Gesture::KeyDown { key } => {
                    last_tap = None;
                    let k = keys::require(&key)?;
                    safety::check(dev, &Action::Key { code: k.code })?;
                    self.key_down(k)?
                }
                Gesture::KeyUp { key } => {
                    last_tap = None;
                    let k = keys::require(&key)?;
                    self.key_up(k)?
                }
                Gesture::Text(text) => {
                    last_tap = None;
                    safe_text(dev, &text)?
                }
                Gesture::Sleep(ms) => {
                    std::thread::sleep(Duration::from_millis(ms));
                    continue;
                }
            };
            if v == "adb-input" {
                used_adb = true;
            }
        }
        Ok(if used_adb { "adb-input" } else { "scrcpy" })
    }
}

impl AndroidInput {
    fn key_down(&mut self, k: Key) -> Result<&'static str, String> {
        let dev = self.dev.as_ref();
        if scrcpy::is_fallback(dev) {
            if k.modifier || k.meta != 0 || self.held_meta != 0 {
                return Err("unsupported_on_android".into());
            }
            adb_keyevent(dev, k.code)?;
            return Ok("adb-input");
        }
        let meta = self.held_meta | k.meta;
        let msg = scrcpy::keycode_message(scrcpy::ACTION_DOWN, k.code, 0, meta);
        let sent = scrcpy::send(dev, &msg)?;
        if sent {
            if k.modifier {
                self.held_meta = meta;
            }
            Ok("scrcpy")
        } else {
            if k.modifier || meta != 0 || self.held_meta != 0 {
                return Err("unsupported_on_android".into());
            }
            adb_keyevent(dev, k.code)?;
            Ok("adb-input")
        }
    }

    fn key_up(&mut self, k: Key) -> Result<&'static str, String> {
        let dev = self.dev.as_ref();
        let meta = self.held_meta | k.meta;
        if scrcpy::is_fallback(dev) {
            if k.modifier || k.meta != 0 || self.held_meta != 0 {
                return Err("unsupported_on_android".into());
            }
            return Ok("adb-input");
        }
        let msg = scrcpy::keycode_message(scrcpy::ACTION_UP, k.code, 0, meta);
        let sent = scrcpy::send(dev, &msg)?;
        if k.modifier {
            self.held_meta &= !k.meta;
        }
        Ok(if sent { "scrcpy" } else { "adb-input" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_click_drag_double_right_scroll_and_keys() {
        let click = plan_gestures(&[
            PlannedEvent::MouseMove { x: 10.2, y: 20.6 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ])
        .unwrap();
        assert_eq!(click, vec![Gesture::Tap { x: 10, y: 21, long: false }]);

        let drag = plan_gestures(&[
            PlannedEvent::MouseMove { x: 10.0, y: 20.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 110.0, y: 220.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ])
        .unwrap();
        assert_eq!(drag, vec![Gesture::Swipe { from: (10, 20), to: (110, 220), ms: SWIPE_MS }]);

        let right = plan_gestures(&[
            PlannedEvent::MouseMove { x: 5.0, y: 6.0 },
            PlannedEvent::MouseDown { button: Button::Right },
            PlannedEvent::MouseUp { button: Button::Right },
        ])
        .unwrap();
        assert_eq!(right, vec![Gesture::Tap { x: 5, y: 6, long: true }]);

        let middle = plan_gestures(&[PlannedEvent::MouseDown { button: Button::Middle }]);
        assert_eq!(middle, Err("unsupported_on_android".into()));

        let scroll = plan_gestures(&[
            PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
            PlannedEvent::Scroll { dx: 0, dy: -2 },
        ])
        .unwrap();
        assert_eq!(scroll, vec![Gesture::Scroll { x: 100, y: 200, dx: 0, dy: -2 }]);

        let keys = plan_gestures(&[
            PlannedEvent::KeyDown { key: "cmd".into() },
            PlannedEvent::KeyDown { key: "t".into() },
            PlannedEvent::KeyUp { key: "t".into() },
            PlannedEvent::KeyUp { key: "cmd".into() },
            PlannedEvent::Unicode { text: "hi".into() },
            PlannedEvent::Sleep { ms: 5 },
        ])
        .unwrap();
        assert_eq!(
            keys,
            vec![
                Gesture::KeyDown { key: "cmd".into() },
                Gesture::KeyDown { key: "t".into() },
                Gesture::KeyUp { key: "t".into() },
                Gesture::KeyUp { key: "cmd".into() },
                Gesture::Text("hi".into()),
                Gesture::Sleep(5),
            ]
        );
    }

    #[test]
    fn escapes_adb_input_text() {
        assert_eq!(adb_input_text_arg("hello world").unwrap(), "'hello%sworld'");
        let arg = adb_input_text_arg("it's \"ok\" & ; $ `x`").unwrap();
        assert!(arg.starts_with('\''));
        assert!(arg.ends_with('\''));
        assert!(arg.contains("it'\\''s"), "single quote not escaped: {arg}");
        assert!(arg.contains("&%s;%s$%s`x`"), "metacharacters/spaces: {arg}");
        assert_eq!(adb_input_text_arg("a & b; $x `y`").unwrap(), "'a%s&%sb;%s$x%s`y`'");
        assert_eq!(adb_input_text_arg("ç"), Err("text_unsupported".into()));
        assert!(printable_ascii("abc ~"));
        assert!(!printable_ascii("a\nb"));
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn converts_scroll_pixels_to_steps_like_linux() {
        assert_eq!(scroll_steps(0), Ok(0));
        assert_eq!(scroll_steps(1), Ok(1));
        assert_eq!(scroll_steps(-1), Ok(-1));
        assert_eq!(scroll_steps(19), Ok(1));
        assert_eq!(scroll_steps(20), Ok(1));
        assert_eq!(scroll_steps(40), Ok(1));
        assert_eq!(scroll_steps(60), Ok(2));
        assert_eq!(scroll_steps(400), Ok(10));
        assert_eq!(scroll_steps(-400), Ok(-10));
        assert_eq!(scroll_steps(40 * 1000), Ok(1000));
        assert_eq!(
            scroll_steps(40 * 1001),
            Err("bad_command: scroll distance too large".into())
        );
        assert_eq!(
            scroll_steps(-40 * 1001),
            Err("bad_command: scroll distance too large".into())
        );
    }

    #[test]
    fn second_tap_rechecks_focus_and_refuses_when_the_front_app_changes() {
        use std::sync::Mutex;
        use crate::adb::{Adb, AdbRunner};
        use crate::config::{DeviceConfig, Policy};
        use crate::device::Shared;
        use freefall_client_core::privacy::TargetBinding;

        struct Runner {
            calls: Arc<Mutex<Vec<Vec<String>>>>,
            focus: Arc<Mutex<String>>,
            png: Vec<u8>,
        }
        impl AdbRunner for Runner {
            fn run(&self, args: &[String], _timeout: Duration) -> Result<Vec<u8>, String> {
                self.calls.lock().unwrap().push(args.to_vec());
                let cmd = args.get(3).map(String::as_str);
                if args.get(2).map(String::as_str) == Some("shell") {
                    match cmd {
                        Some("dumpsys window") => {
                            let f = self.focus.lock().unwrap().clone();
                            return Ok(format!(
                                "  mCurrentFocus=Window{{a1 u0 {f}}}\n  mShowingLockscreen=false\n  isKeyguardShowing=false\n"
                            )
                            .into_bytes());
                        }
                        Some("input tap 10 11") => {
                            *self.focus.lock().unwrap() = "com.other/.Main".into();
                            return Ok(Vec::new());
                        }
                        _ => return Ok(Vec::new()),
                    }
                }
                if args.get(2).map(String::as_str) == Some("exec-out")
                    && cmd == Some("screencap | gzip -1")
                {
                    return Ok(self.png.clone());
                }
                Ok(Vec::new())
            }
        }

        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 640, 800);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&vec![100u8; 640 * 800]).unwrap();
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let focus = Arc::new(Mutex::new("com.example/.Main".to_string()));
        let adb = Adb::with_runner(
            "input-repeat-focus",
            Arc::new(Runner { calls: calls.clone(), focus, png }),
        );
        let dev = Arc::new(Device {
            name: "test".into(),
            cfg: DeviceConfig {
                serial: "input-repeat-focus".into(),
                policy: Policy::Playground,
                ..DeviceConfig::default()
            },
            adb,
            binding: TargetBinding { pid: 1, start_time: 1 },
            shared: Mutex::new(Shared {
                size: (640, 800),
                last_thumb: Some(crate::device::Thumb { w: 80, h: 100, px: vec![100; 8000] }),
                focus: Some("com.example/.Main".into()),
                ..Shared::default()
            }),
            boot_id: "boot".into(),
        });
        scrcpy::force_adb_input(&dev);
        let mut input = AndroidInput::new(dev);
        let err = input
            .post(
                &[
                    PlannedEvent::MouseMove { x: 10.0, y: 11.0 },
                    PlannedEvent::MouseDown { button: Button::Left },
                    PlannedEvent::MouseUp { button: Button::Left },
                    PlannedEvent::MouseDown { button: Button::Left },
                    PlannedEvent::MouseUp { button: Button::Left },
                ],
                Mode::Drive,
                None,
            )
            .unwrap_err();
        assert_eq!(err, safety::STALE_FOCUS);
        let taps = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.get(3).map(String::as_str) == Some("input tap 10 11"))
            .count();
        assert_eq!(taps, 1, "the refused second tap must not be injected");
    }

    #[test]
    fn scrcpy_scroll_sign_is_negative_for_downward_pixels() {
        let down = scroll_steps(40).unwrap();
        let msg = scrcpy_scroll_event(10, 20, 640, 800, 0, down);
        let bytes = scrcpy::encode(&msg).unwrap();
        let vscroll = i16::from_be_bytes([bytes[15], bytes[16]]);
        assert_eq!(vscroll, -scrcpy::SCROLL_ONE);

        let up = scroll_steps(-400).unwrap();
        let msg = scrcpy_scroll_event(10, 20, 640, 800, 0, up);
        let bytes = scrcpy::encode(&msg).unwrap();
        let vscroll = i16::from_be_bytes([bytes[15], bytes[16]]);
        assert_eq!(vscroll, scrcpy::scroll_fixed(10));
    }
}
