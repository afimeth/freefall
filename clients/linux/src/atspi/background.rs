//! Background mode on Linux: planned pointer and key events become AT-SPI
//! actions on the target, never pointer or keyboard input. [`classify`] is
//! the pure event-to-action table; [`AtspiBackground`] (Linux) runs it.

use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;

/// What a batch of planned events does in Background mode.
#[derive(Debug, Clone, PartialEq)]
pub enum BgAction {
    /// Left click or double click at a global point: the target element
    /// there is pressed.
    PressAt { x: f64, y: f64 },
    /// Text inserted into the focused editable field.
    InsertFocused(String),
    /// Return/Enter alone: the focused element's default action.
    ReturnFocused,
    /// Only waits.
    Wait { ms: u64 },
}

fn refuse(what: &str) -> String {
    format!("bad_command: {what} needs drive mode on Linux")
}

fn button_name(b: &Button) -> &'static str {
    match b {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
    }
}

fn is_return(k: &str) -> bool {
    k.eq_ignore_ascii_case("return") || k.eq_ignore_ascii_case("enter")
}

/// The table:
///
/// | events | action |
/// |---|---|
/// | move, (down left, up left) ×1 or ×2 | `PressAt` |
/// | unicode | `InsertFocused` |
/// | key down/up of return or enter alone | `ReturnFocused` |
/// | sleeps only | `Wait` |
/// | any other key, scroll, right or middle button, drag, a lone move | `bad_command: … needs drive mode on Linux` |
pub fn classify(events: &[PlannedEvent]) -> Result<BgAction, String> {
    use PlannedEvent::*;
    // Sleeps between events carry no action of their own.
    let ev: Vec<&PlannedEvent> = events.iter().filter(|e| !matches!(e, Sleep { .. })).collect();
    if ev.is_empty() {
        let ms = events.iter().map(|e| if let Sleep { ms } = e { *ms } else { 0 }).sum();
        return Ok(BgAction::Wait { ms });
    }
    // Refusals that hold wherever the event sits in the batch.
    for e in &ev {
        match e {
            Scroll { .. } => return Err(refuse("scroll")),
            MouseDown { button } | MouseUp { button } if *button != Button::Left => {
                return Err(refuse(&format!("{} button", button_name(button))));
            }
            _ => {}
        }
    }
    let moves = ev.iter().filter(|e| matches!(e, MouseMove { .. })).count();
    let keys: Vec<&str> = ev
        .iter()
        .filter_map(|e| match e {
            KeyDown { key } | KeyUp { key } => Some(key.as_str()),
            _ => None,
        })
        .collect();
    match ev.as_slice() {
        [Unicode { text }] => Ok(BgAction::InsertFocused(text.clone())),
        [KeyDown { key: a }, KeyUp { key: b }] if is_return(a) && is_return(b) => Ok(BgAction::ReturnFocused),
        [MouseMove { x, y }, rest @ ..]
            if moves == 1
                && (rest.len() == 2 || rest.len() == 4)
                && rest.chunks(2).all(|c| matches!(c, [MouseDown { .. }, MouseUp { .. }])) =>
        {
            Ok(BgAction::PressAt { x: *x, y: *y })
        }
        [MouseMove { .. }, rest @ ..] if moves == 1 && rest.len() == 6 && keys.is_empty() => Err(refuse("triple click")),
        _ if moves >= 2 => Err(refuse("drag")),
        [MouseMove { .. }] => Err(refuse("pointer move")),
        _ if !keys.is_empty() => {
            let mut uniq: Vec<&str> = Vec::new();
            for k in keys {
                if !uniq.contains(&k) {
                    uniq.push(k);
                }
            }
            Err(refuse(&format!("key {}", uniq.join("+"))))
        }
        _ => Err(refuse("this event sequence")),
    }
}

#[cfg(target_os = "linux")]
pub use live::AtspiBackground;

#[cfg(target_os = "linux")]
mod live {
    use super::{BgAction, classify};
    use crate::atspi::live::Shared;
    use freefall_client_core::plan::PlannedEvent;
    use freefall_client_core::privacy::TargetBinding;

    /// The Background-mode poster. Shares the backend's a11y connection.
    #[derive(Clone)]
    pub struct AtspiBackground {
        pub(crate) shared: Shared,
    }

    impl AtspiBackground {
        /// Same signature as `input::BackgroundPoster::post`.
        pub fn post_events(&mut self, events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
            match classify(events)? {
                BgAction::PressAt { x, y } => self.shared.press_at(target, [x, y]),
                BgAction::InsertFocused(text) => self.shared.insert_focused(target, &text),
                BgAction::ReturnFocused => self.shared.return_focused(target),
                BgAction::Wait { ms } => {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    Ok("noop")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::lines::parse;
    use freefall_client_core::plan::{Mapping, plan};

    const MAP: Mapping = Mapping { region: [0.0, 0.0, 1280.0, 800.0], frame: [1280, 800] };

    fn line(s: &str) -> Result<BgAction, String> {
        classify(&plan(&parse(s).unwrap(), &MAP).unwrap())
    }

    #[test]
    fn background_event_to_action_table() {
        assert_eq!(line("click 100 200"), Ok(BgAction::PressAt { x: 100.5, y: 200.5 }));
        assert_eq!(line("double 100 200"), Ok(BgAction::PressAt { x: 100.5, y: 200.5 }));
        assert_eq!(line("click 100 200 x2"), Ok(BgAction::PressAt { x: 100.5, y: 200.5 }));
        assert_eq!(line(r#"type "merhaba ğüşıöç""#), Ok(BgAction::InsertFocused("merhaba ğüşıöç".into())));
        assert_eq!(line("press return"), Ok(BgAction::ReturnFocused));
        assert_eq!(line("press enter"), Ok(BgAction::ReturnFocused));
        assert_eq!(line("wait 250"), Ok(BgAction::Wait { ms: 250 }));
    }

    #[test]
    fn background_refuses_what_needs_drive_mode() {
        assert_eq!(line("click 100 200 right"), Err("bad_command: right button needs drive mode on Linux".into()));
        assert_eq!(line("click 100 200 middle"), Err("bad_command: middle button needs drive mode on Linux".into()));
        assert_eq!(line("click 100 200 x3"), Err("bad_command: triple click needs drive mode on Linux".into()));
        assert_eq!(line("scroll 100 200 0 -3"), Err("bad_command: scroll needs drive mode on Linux".into()));
        assert_eq!(line("drag 10 10 300 300"), Err("bad_command: drag needs drive mode on Linux".into()));
        assert_eq!(line("move 10 10"), Err("bad_command: pointer move needs drive mode on Linux".into()));
        assert_eq!(line("press ctrl+a"), Err("bad_command: key ctrl+a needs drive mode on Linux".into()));
        assert_eq!(line("press tab"), Err("bad_command: key tab needs drive mode on Linux".into()));
        assert_eq!(line("press ctrl+return"), Err("bad_command: key ctrl+return needs drive mode on Linux".into()));
        assert_eq!(line("hold shift"), Err("bad_command: key shift needs drive mode on Linux".into()));
        // A mixed batch is refused, never half-done.
        let mut ev = plan(&parse(r#"type "x""#).unwrap(), &MAP).unwrap();
        ev.extend(plan(&parse("press return").unwrap(), &MAP).unwrap());
        assert_eq!(classify(&ev), Err("bad_command: key return needs drive mode on Linux".into()));
    }
}
