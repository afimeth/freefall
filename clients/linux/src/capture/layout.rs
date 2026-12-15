//! Display ids and geometry from the portal's monitor streams, and output
//! names from `kscreen-doctor -j`. Pure functions.

use freefall_client_core::protocol::DisplayInfo;

/// What the portal says about one monitor stream (logical coordinates), plus
/// the negotiated buffer width once known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorGeom {
    pub position: (i32, i32),
    pub size: (i32, i32),
    pub buffer_width: Option<u32>,
}

/// Stream indices in display order: ids 1..n follow position, x then y, so
/// the numbering is stable between runs whatever order the portal used.
pub fn monitor_order(monitors: &[MonitorGeom]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..monitors.len()).collect();
    idx.sort_by_key(|&i| (monitors[i].position.0, monitors[i].position.1, i));
    idx
}

/// One display: logical rect from the stream, scale = buffer px / logical px.
pub fn display_info(id: u32, m: &MonitorGeom) -> DisplayInfo {
    let w = m.size.0.max(1) as f64;
    let scale = match m.buffer_width {
        Some(bw) if bw > 0 => bw as f64 / w,
        _ => 1.0,
    };
    DisplayInfo { id, width_pt: w, height_pt: m.size.1.max(1) as f64, scale, origin: [m.position.0 as f64, m.position.1 as f64] }
}

/// Displays 1..n with the stream index each one reads from.
pub fn layout(monitors: &[MonitorGeom]) -> Vec<(usize, DisplayInfo)> {
    monitor_order(monitors).into_iter().enumerate().map(|(n, i)| (i, display_info(n as u32 + 1, &monitors[i]))).collect()
}

/// One enabled output from `kscreen-doctor -j`, logical rect.
#[derive(Debug, Clone, PartialEq)]
pub struct KOutput {
    pub name: String,
    pub rect: [f64; 4],
    pub scale: f64,
}

/// Enabled outputs of `kscreen-doctor -j`. The JSON `size` is the mode in
/// pixels; logical = size / scale, swapped for 90/270 degree rotations
/// (rotation 2 = left, 8 = right).
pub fn parse_kscreen(json: &str) -> Vec<KOutput> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let Some(outputs) = v.get("outputs").and_then(|o| o.as_array()) else { return Vec::new() };
    let mut out = Vec::new();
    for o in outputs {
        let on = o.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false)
            && o.get("connected").and_then(|e| e.as_bool()).unwrap_or(true);
        if !on {
            continue;
        }
        let num = |a: &str, b: &str| o.get(a).and_then(|x| x.get(b)).and_then(|x| x.as_f64());
        let (Some(x), Some(y), Some(w), Some(h)) = (num("pos", "x"), num("pos", "y"), num("size", "width"), num("size", "height"))
        else {
            continue;
        };
        let scale = o.get("scale").and_then(|s| s.as_f64()).filter(|s| *s > 0.0).unwrap_or(1.0);
        let rot = o.get("rotation").and_then(|r| r.as_u64()).unwrap_or(1);
        let (w, h) = if rot == 2 || rot == 8 { (h, w) } else { (w, h) };
        let name = o.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
        out.push(KOutput { name, rect: [x, y, (w / scale).round(), (h / scale).round()], scale });
    }
    out.sort_by(|a, b| (a.rect[0], a.rect[1]).partial_cmp(&(b.rect[0], b.rect[1])).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// Displays built from kscreen outputs (Private mode has no monitor streams).
pub fn displays_from_outputs(outputs: &[KOutput]) -> Vec<DisplayInfo> {
    outputs
        .iter()
        .enumerate()
        .map(|(n, o)| DisplayInfo { id: n as u32 + 1, width_pt: o.rect[2], height_pt: o.rect[3], scale: o.scale, origin: [o.rect[0], o.rect[1]] })
        .collect()
}

/// Output name per display, matched on the logical origin (within 1 pt);
/// `screen-<id>` when no output matches.
pub fn names_by_position(displays: &[DisplayInfo], outputs: &[KOutput]) -> Vec<(u32, String)> {
    displays
        .iter()
        .map(|d| {
            let name = outputs
                .iter()
                .find(|o| (o.rect[0] - d.origin[0]).abs() <= 1.0 && (o.rect[1] - d.origin[1]).abs() <= 1.0 && !o.name.is_empty())
                .map(|o| o.name.clone())
                .unwrap_or_else(|| format!("screen-{}", d.id));
            (d.id, name)
        })
        .collect()
}

/// Private mode: which of the target's windows the user picked, by the
/// window stream's logical size (±2 px on both axes). None = the stream is
/// not one of the target's windows: fail closed.
pub fn match_stream_window(stream_size: (i32, i32), window_sizes: &[[f64; 2]]) -> Option<usize> {
    const TOL: f64 = 2.0;
    let (sw, sh) = (stream_size.0 as f64, stream_size.1 as f64);
    window_sizes
        .iter()
        .enumerate()
        .filter(|(_, s)| (s[0] - sw).abs() <= TOL && (s[1] - sh).abs() <= TOL)
        .min_by(|a, b| {
            let d = |s: &[f64; 2]| (s[0] - sw).abs() + (s[1] - sh).abs();
            d(a.1).partial_cmp(&d(b.1)).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(i, _)| i)
}

/// Logical sizes a buffer of `buffer` px may stand for, one per candidate
/// scale (duplicates removed).
pub fn logical_candidates(buffer: (u32, u32), scales: &[f64]) -> Vec<(i32, i32)> {
    let mut out: Vec<(i32, i32)> = Vec::new();
    for &s in scales {
        if s <= 0.0 {
            continue;
        }
        let c = ((buffer.0 as f64 / s).round() as i32, (buffer.1 as f64 / s).round() as i32);
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}
