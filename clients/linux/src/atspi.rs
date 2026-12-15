//! AT-SPI accessibility for the bound target application.
//!
//! The pure parts compile and are tested on any OS: [`role`], [`Accessible`]
//! and [`to_ax`] normalize nodes; [`coords`] places window-relative extents in
//! frame pixels; [`tree`] filters the registry down to the target and walks it
//! with caps; [`act`] picks actions; [`background`] maps planned events to
//! accessibility actions.
//!
//! The live backend (Linux only) talks to the a11y bus with zbus: [`connect`]
//! returns an [`AtspiBackend`] implementing the core `Accessibility` trait,
//! and [`AtspiBackend::background`] gives the Background-mode poster. Only the
//! application whose D-Bus connection pid and /proc start time match the
//! `TargetBinding` is ever walked; other applications are neither walked,
//! kept nor logged.

use freefall_client_core::privacy::{AxNode, TargetBinding};

pub mod act;
pub mod background;
pub mod coords;
pub mod tree;

#[cfg(target_os = "linux")]
pub mod bus;
#[cfg(target_os = "linux")]
mod live;

#[cfg(target_os = "linux")]
pub use background::AtspiBackground;
#[cfg(target_os = "linux")]
pub use bus::enable_a11y;
#[cfg(target_os = "linux")]
pub use live::{AtspiBackend, AtspiFront, connect};

/// Global logical rectangles `[x, y, w, h]` (KWin frame geometry, decorations
/// included) of the target's visible top-level windows. The integrator
/// implements it with the capture package's KWin window list.
pub trait WindowGeometry {
    fn target_windows(&self, target: TargetBinding) -> Vec<[f64; 4]>;
}

/// AT-SPI role name (Accessible.GetRoleName) to a normalized role. The second
/// value is true for protected text, which is never listed.
pub fn role(name: &str) -> (&'static str, bool) {
    match name {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" | "button menu" | "push button menu" => ("button", false),
        "text" | "entry" | "editbar" | "terminal" => ("field", false),
        "link" => ("link", false),
        "page tab" => ("tab", false),
        "menu item" | "check menu item" | "radio menu item" | "menu" | "tearoff menu item" => ("menuitem", false),
        "table cell" => ("cell", false),
        "list item" | "table row" | "tree item" => ("row", false),
        "check box" => ("checkbox", false),
        "radio button" => ("radio", false),
        "combo box" => ("combobox", false),
        "slider" | "spin button" => ("slider", false),
        "label" | "static" | "paragraph" | "heading" | "caption" => ("text", false),
        "image" | "icon" => ("image", false),
        "frame" | "window" | "dialog" => ("window", false),
        _ => ("group", false),
    }
}

#[derive(Debug, Clone, Default)]
pub struct Accessible {
    pub role_name: String,
    pub name: String,
    pub description: String,
    /// Text interface contents; never read for protected text.
    pub text: Option<String>,
    /// STATE_ENABLED / STATE_SENSITIVE.
    pub enabled: bool,
    /// Component.GetExtents mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    pub children: Vec<Accessible>,
}

/// Every accessible of one application shares its process, so the backend
/// passes the application's binding (D-Bus connection pid plus /proc start
/// time); the tree of any other application is never walked.
pub fn to_ax(a: &Accessible, app: TargetBinding) -> AxNode {
    let (role, secure) = role(&a.role_name);
    let some = |s: &str| (!s.trim().is_empty()).then(|| s.to_string());
    AxNode {
        role: role.to_string(),
        title: some(&a.name),
        label: some(&a.description),
        placeholder: None,
        id: None,
        value: if secure { None } else { a.text.clone() },
        enabled: a.enabled,
        secure,
        owner: Some(app),
        rect: a.rect,
        children: if secure { Vec::new() } else { a.children.iter().map(|c| to_ax(c, app)).collect() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::privacy::element_table;

    #[test]
    fn menu_buttons_and_menus_are_listed() {
        assert_eq!(role("button menu"), ("button", false));
        assert_eq!(role("menu"), ("menuitem", false));
        assert_eq!(role("popup menu"), ("group", false));
    }

    #[test]
    fn protected_text_is_never_listed() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(), name: name.into(), enabled: true, rect, ..Default::default()
        };
        let mut pw = acc("password text", "Password", [0, 30, 100, 20]);
        pw.text = Some("secret".into());
        let mut win = acc("frame", "Login", [0, 0, 300, 200]);
        win.children = vec![acc("entry", "User", [0, 0, 100, 20]), pw, acc("push button", "Log in", [0, 60, 80, 20])];
        let node = to_ax(&win, app);
        assert!(node.children[1].secure && node.children[1].value.is_none());
        let (table, _) = element_table(&[node], app, [300, 200]);
        let names: Vec<_> = table.iter().map(|e| e.title.clone().unwrap()).collect();
        assert_eq!(names, ["User", "Log in"]);
        assert_eq!(role("spin button"), ("slider", false));
        assert_eq!(role("unknown thing"), ("group", false));
    }
}
