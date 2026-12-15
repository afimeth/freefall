//! Window-relative AT-SPI extents to frame pixels. Pure.
//!
//! On Wayland, `GetExtents(SCREEN)` is not global: Qt and GTK report
//! coordinates relative to their own window. So the backend always asks for
//! `GetExtents(WINDOW)` (relative to the client area), adds the decoration
//! offset and the window's global origin from KWin (frame geometry, logical
//! points), then maps global points into the pixels of the frame that shows
//! `region` at `frame` size.

/// A rect no frame contains: its centre is off the frame, so the core's
/// element table drops it.
pub const OFF_FRAME: [i64; 4] = [-1, -1, 0, 0];

/// Decoration offset `[left, top]` from the KWin frame size `(fw, fh)` and the
/// client size `(cw, ch)` the toplevel accessible reports: borders are equal
/// left, right and bottom, the title bar takes the rest of the height.
pub fn decoration(frame_size: [f64; 2], client_size: [f64; 2]) -> [f64; 2] {
    let left = ((frame_size[0] - client_size[0]) / 2.0).max(0.0);
    let top = (frame_size[1] - client_size[1] - left).max(0.0);
    [left, top]
}

/// `win_rel` (`[x, y, w, h]` relative to the client area) to pixels of the
/// frame showing `region` (global `[x, y, w, h]`) at `frame` `[w, h]` pixels.
/// Edges are rounded, not sizes, so adjacent rects stay adjacent.
pub fn to_frame_px(win_rel: [i64; 4], window_origin: [f64; 2], deco: [f64; 2], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    if region[2] <= 0.0 || region[3] <= 0.0 || frame[0] == 0 || frame[1] == 0 {
        return OFF_FRAME;
    }
    let sx = frame[0] as f64 / region[2];
    let sy = frame[1] as f64 / region[3];
    let gx = window_origin[0] + deco[0] + win_rel[0] as f64;
    let gy = window_origin[1] + deco[1] + win_rel[1] as f64;
    let x0 = ((gx - region[0]) * sx).round() as i64;
    let y0 = ((gy - region[1]) * sy).round() as i64;
    let x1 = ((gx + win_rel[2] as f64 - region[0]) * sx).round() as i64;
    let y1 = ((gy + win_rel[3] as f64 - region[1]) * sy).round() as i64;
    [x0, y0, x1 - x0, y1 - y0]
}

/// A global point to client-area coordinates of a window (the inverse of the
/// first step of [`to_frame_px`]), rounded down for `GetAccessibleAtPoint`.
pub fn to_window(global: [f64; 2], window_origin: [f64; 2], deco: [f64; 2]) -> [i32; 2] {
    [
        (global[0] - window_origin[0] - deco[0]).floor() as i32,
        (global[1] - window_origin[1] - deco[1]).floor() as i32,
    ]
}

/// Whether the global point lies inside `rect` (`[x, y, w, h]`, right and
/// bottom edges excluded).
pub fn contains(rect: [f64; 4], p: [f64; 2]) -> bool {
    p[0] >= rect[0] && p[1] >= rect[1] && p[0] < rect[0] + rect[2] && p[1] < rect[1] + rect[3]
}

/// Largest decoration KWin's themes draw: side borders and the title bar.
const MAX_SIDE: f64 = 40.0;
const MAX_TOP: f64 = 120.0;

/// Which KWin frame rect belongs to a toplevel accessible of client size
/// `client`: the frame is at least as big (1 pt of rounding allowed), its
/// decoration is plausible, and it is the tightest such fit. `taken` frames
/// are already matched to another toplevel.
pub fn match_window(client: [f64; 2], frames: &[[f64; 4]], taken: &[usize]) -> Option<usize> {
    frames
        .iter()
        .enumerate()
        .filter(|(i, _)| !taken.contains(i))
        .filter_map(|(i, f)| {
            let (dw, dh) = (f[2] - client[0], f[3] - client[1]);
            (dw >= -1.0 && dh >= -1.0 && dw <= 2.0 * MAX_SIDE && dh <= MAX_TOP + MAX_SIDE).then_some((i, dw.max(0.0) + dh.max(0.0)))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Intersection over union of two `[x, y, w, h]` rects (live checks).
pub fn iou(a: [i64; 4], b: [i64; 4]) -> f64 {
    let ix = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let iy = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if ix <= 0 || iy <= 0 {
        return 0.0;
    }
    let inter = (ix * iy) as f64;
    inter / ((a[2] * a[3] + b[2] * b[3]) as f64 - inter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoration_from_frame_and_client_sizes() {
        // Breeze: 1 pt borders, 30 pt title bar.
        assert_eq!(decoration([802.0, 631.0], [800.0, 600.0]), [1.0, 30.0]);
        // Borderless (maximized): only the title bar.
        assert_eq!(decoration([1280.0, 800.0], [1280.0, 770.0]), [0.0, 30.0]);
        // No decoration at all, and a frame smaller than the client by rounding.
        assert_eq!(decoration([640.0, 480.0], [640.0, 480.0]), [0.0, 0.0]);
        assert_eq!(decoration([639.5, 479.5], [640.0, 480.0]), [0.0, 0.0]);
    }

    #[test]
    fn window_to_global_to_frame_pixels() {
        // Scale 1, whole display, no decoration: identity plus origin.
        assert_eq!(to_frame_px([10, 20, 30, 40], [100.0, 50.0], [0.0, 0.0], [0.0, 0.0, 1280.0, 800.0], [1280, 800]), [110, 70, 30, 40]);
        // Decorations shift into the client area.
        assert_eq!(to_frame_px([0, 0, 80, 24], [100.0, 50.0], [1.0, 30.0], [0.0, 0.0, 1280.0, 800.0], [1280, 800]), [101, 80, 80, 24]);
        // Scale 1.25: a 1536x960-point display streamed at 1920x1200 pixels.
        assert_eq!(to_frame_px([0, 0, 80, 24], [188.8, 209.2], [1.0, 30.0], [0.0, 0.0, 1536.0, 960.0], [1920, 1200]), [237, 299, 100, 30]);
        // Downscaled frame (0.5 px per point) with a region offset (second display at x=1536).
        assert_eq!(to_frame_px([10, 10, 100, 50], [1600.0, 40.0], [0.0, 0.0], [1536.0, 0.0, 1920.0, 1080.0], [960, 540]), [37, 25, 50, 25]);
        // Private-mode region: the frame shows just the window.
        assert_eq!(to_frame_px([0, 0, 50, 50], [300.0, 200.0], [2.0, 32.0], [300.0, 200.0, 804.0, 632.0], [1608, 1264]), [4, 64, 100, 100]);
        // A degenerate mapping never yields an on-frame rect.
        assert_eq!(to_frame_px([0, 0, 5, 5], [0.0, 0.0], [0.0, 0.0], [0.0, 0.0, 0.0, 0.0], [10, 10]), OFF_FRAME);
    }

    #[test]
    fn global_points_back_to_window_coordinates() {
        assert_eq!(to_window([141.0, 110.5], [100.0, 50.0], [1.0, 30.0]), [40, 30]);
        assert!(contains([100.0, 50.0, 802.0, 631.0], [100.0, 50.0]));
        assert!(!contains([100.0, 50.0, 802.0, 631.0], [902.0, 60.0]));
        assert!(!contains([100.0, 50.0, 802.0, 631.0], [99.9, 60.0]));
    }

    #[test]
    fn toplevels_match_the_tightest_plausible_frame() {
        let frames = [[0.0, 0.0, 1282.0, 831.0], [50.0, 50.0, 402.0, 331.0], [0.0, 0.0, 400.0, 100.0]];
        assert_eq!(match_window([400.0, 300.0], &frames, &[]), Some(1));
        assert_eq!(match_window([1280.0, 800.0], &frames, &[]), Some(0));
        assert_eq!(match_window([400.0, 300.0], &frames, &[1]), None);
        assert_eq!(match_window([400.0, 100.0], &frames, &[]), Some(2));
        assert_eq!(match_window([2000.0, 100.0], &frames, &[]), None);
    }

    #[test]
    fn iou_of_rects() {
        assert_eq!(iou([0, 0, 10, 10], [0, 0, 10, 10]), 1.0);
        assert_eq!(iou([0, 0, 10, 10], [20, 0, 10, 10]), 0.0);
        assert!((iou([0, 0, 10, 10], [5, 0, 10, 10]) - 50.0 / 150.0).abs() < 1e-9);
    }
}
