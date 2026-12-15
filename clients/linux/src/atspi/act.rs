//! Which AT-SPI calls an element action becomes. Pure; the live backend
//! issues the calls.

/// Action names Press prefers, in order.
const PRESS_NAMES: [&str; 5] = ["click", "press", "activate", "toggle", "jump"];

/// The index for `Action.DoAction`: the first action (by priority of
/// [`PRESS_NAMES`], case-insensitive) the element offers, else 0.
pub fn pick_action(names: &[String]) -> usize {
    PRESS_NAMES
        .iter()
        .find_map(|want| names.iter().position(|n| n.trim().eq_ignore_ascii_case(want)))
        .unwrap_or(0)
}

/// How an Insert reaches the element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertVia {
    /// `EditableText.InsertText` at the caret → `ax-insert`.
    InsertAtCaret,
    /// `EditableText.SetTextContents` on an empty field → `ax-value`.
    SetContents,
}

/// Refuses protected and non-editable elements; empty fields get their
/// contents set, others an insert at the caret.
pub fn insert_via(protected: bool, editable: bool, char_count: i32) -> Result<InsertVia, String> {
    if protected {
        return Err("bad_command: element is protected text".into());
    }
    if !editable {
        return Err("bad_command: element is not editable".into());
    }
    Ok(if char_count <= 0 { InsertVia::SetContents } else { InsertVia::InsertAtCaret })
}

pub fn via(i: InsertVia) -> &'static str {
    match i {
        InsertVia::InsertAtCaret => "ax-insert",
        InsertVia::SetContents => "ax-value",
    }
}

/// What a Background-mode click does to the element found at the point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickKind {
    /// A control: its preferred action → `ax-press`.
    Press,
    /// A text field: focus it → `ax-focus` (a click into a field focuses it).
    Focus,
}

/// Controls a click presses, by normalized role; text fields are focused;
/// anything else (panels, fillers, labels) is passed through to its parent.
pub fn click_kind(role_name: &str, editable: bool) -> Option<ClickKind> {
    let (role, protected) = super::role(role_name);
    match role {
        "field" => Some(ClickKind::Focus),
        _ if protected => Some(ClickKind::Focus),
        "button" | "link" | "tab" | "menuitem" | "checkbox" | "radio" | "combobox" | "row" | "cell" | "slider" => {
            Some(ClickKind::Press)
        }
        _ if editable => Some(ClickKind::Focus),
        _ => None,
    }
}

/// What `press #N` does: a control with an action runs it; a text field
/// (no action of its own) is focused, as the planner prompt promises
/// ("on a text field it focuses it"); anything else is refused.
pub fn press_kind(role_name: &str, editable: bool, has_action: bool) -> Option<ClickKind> {
    match click_kind(role_name, editable) {
        Some(ClickKind::Focus) if !has_action => Some(ClickKind::Focus),
        _ if has_action => Some(ClickKind::Press),
        Some(ClickKind::Focus) => Some(ClickKind::Focus),
        _ => None,
    }
}

/// After `GrabFocus` answered `granted`: is the focus step a success, and
/// should the field be remembered as Background mode's typing target?
/// A field in an inactive window (the normal Background case) refuses
/// focus; it is still the field the planner aimed at, so `type` goes there.
pub fn focus_outcome(granted: bool, already_focused: bool, editable: bool) -> Result<bool, String> {
    match (granted || already_focused, editable) {
        (true, e) => Ok(e),
        (false, true) => Ok(true),
        (false, false) => Err("bad_command: the element refused focus".into()),
    }
}

/// Where Background `type` goes: the toolkit's focused field, else the
/// field the last press/focus aimed at, else nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeInto {
    Focused,
    Remembered,
}

pub fn type_into(focused_editable: bool, remembered_editable: bool) -> Option<TypeInto> {
    if focused_editable {
        Some(TypeInto::Focused)
    } else if remembered_editable {
        Some(TypeInto::Remembered)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn pick_action_priorities() {
        assert_eq!(pick_action(&s(&["showMenu", "Press", "SetFocus"])), 1);
        assert_eq!(pick_action(&s(&["toggle", "click"])), 1);
        assert_eq!(pick_action(&s(&["jump", "activate"])), 1);
        assert_eq!(pick_action(&s(&["jump", "toggle"])), 1);
        assert_eq!(pick_action(&s(&["expand or contract", "jump"])), 1);
        assert_eq!(pick_action(&s(&["showMenu", "SetFocus"])), 0);
        assert_eq!(pick_action(&[]), 0);
    }

    #[test]
    fn clicks_press_controls_and_focus_fields() {
        assert_eq!(click_kind("push button", false), Some(ClickKind::Press));
        assert_eq!(click_kind("check box", false), Some(ClickKind::Press));
        assert_eq!(click_kind("menu item", false), Some(ClickKind::Press));
        assert_eq!(click_kind("text", true), Some(ClickKind::Focus));
        assert_eq!(click_kind("password text", true), Some(ClickKind::Focus));
        assert_eq!(click_kind("document text", true), Some(ClickKind::Focus));
        assert_eq!(click_kind("filler", false), None);
        assert_eq!(click_kind("panel", false), None);
        assert_eq!(click_kind("label", false), None);
    }

    #[test]
    fn press_on_a_field_focuses_it() {
        assert_eq!(press_kind("text", true, false), Some(ClickKind::Focus));
        assert_eq!(press_kind("document text", true, false), Some(ClickKind::Focus));
        assert_eq!(press_kind("password text", false, false), Some(ClickKind::Focus));
        assert_eq!(press_kind("push button", false, true), Some(ClickKind::Press));
        // A field with its own action (a combo box entry) keeps the action.
        assert_eq!(press_kind("text", true, true), Some(ClickKind::Press));
        assert_eq!(press_kind("label", false, false), None);
        assert_eq!(press_kind("push button", false, false), None);
    }

    #[test]
    fn focus_in_an_inactive_window_remembers_the_field() {
        assert_eq!(focus_outcome(true, false, true), Ok(true));
        assert_eq!(focus_outcome(false, true, true), Ok(true));
        assert_eq!(focus_outcome(false, false, true), Ok(true));
        assert_eq!(focus_outcome(true, false, false), Ok(false));
        assert!(focus_outcome(false, false, false).is_err());
    }

    #[test]
    fn typing_prefers_the_toolkit_focus() {
        assert_eq!(type_into(true, true), Some(TypeInto::Focused));
        assert_eq!(type_into(false, true), Some(TypeInto::Remembered));
        assert_eq!(type_into(false, false), None);
    }

    #[test]
    fn insert_refuses_protected_and_non_editable() {
        assert_eq!(insert_via(true, true, 0), Err("bad_command: element is protected text".into()));
        assert_eq!(insert_via(false, false, 3), Err("bad_command: element is not editable".into()));
        assert_eq!(insert_via(false, true, 0).map(via), Ok("ax-value"));
        assert_eq!(insert_via(false, true, 12).map(via), Ok("ax-insert"));
    }
}
