//! X11 capture: not built yet. KDE Plasma on Wayland goes through the
//! ScreenCast portal ([`super::open`]). An x11rb root grab is a possible
//! follow-up.

pub const NOT_BUILT: &str = "X11 capture is not built yet; use a Wayland session";

/// Always fails: there is no X11 capture backend yet.
pub fn open() -> Result<std::convert::Infallible, String> {
    Err(NOT_BUILT.to_string())
}
