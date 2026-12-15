//! Raw PipeWire pixels to JPEG: pixel format to RGB, a box-filter downscale
//! so the long edge is at most `max_edge`, then `jpeg-encoder`.
//!
//! Pure functions, no PipeWire or D-Bus, so they are tested on fixtures.

use std::time::Instant;

/// The SHM formats the stream offers. Names follow SPA: the letters give the
/// byte order in memory (`BGRx` = B, G, R, padding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum PixelFormat {
    BGRx,
    RGBx,
    xBGR,
    xRGB,
    BGRA,
    RGBA,
}

impl PixelFormat {
    pub const ALL: [PixelFormat; 6] =
        [PixelFormat::BGRx, PixelFormat::RGBx, PixelFormat::xBGR, PixelFormat::xRGB, PixelFormat::BGRA, PixelFormat::RGBA];

    /// Byte offsets of R, G and B inside one 4-byte pixel.
    pub fn rgb_offsets(self) -> [usize; 3] {
        match self {
            PixelFormat::BGRx | PixelFormat::BGRA => [2, 1, 0],
            PixelFormat::RGBx | PixelFormat::RGBA => [0, 1, 2],
            PixelFormat::xRGB => [1, 2, 3],
            PixelFormat::xBGR => [3, 2, 1],
        }
    }
}

pub const BYTES_PER_PIXEL: usize = 4;

/// One buffer copied out of the stream. `data` holds `height` rows of
/// `stride` bytes (stride may include padding past `width * 4`).
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    /// When the buffer arrived (monotonic).
    pub at: Instant,
}

impl RawFrame {
    fn check(&self) -> Result<(), String> {
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 {
            return Err("capture: empty frame".into());
        }
        if self.stride < w * BYTES_PER_PIXEL {
            return Err(format!("capture: stride {} shorter than a row of {w} pixels", self.stride));
        }
        // The last row needs only its pixels, not its padding.
        let need = self.stride * (h - 1) + w * BYTES_PER_PIXEL;
        if self.data.len() < need {
            return Err(format!("capture: buffer has {} bytes, the frame needs {need}", self.data.len()));
        }
        Ok(())
    }
}

/// Output size so the long edge is at most `max_edge`, keeping the aspect
/// ratio. Never upscales, never returns 0.
pub fn scaled_size(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height);
    if max_edge == 0 || long <= max_edge {
        return (width.max(1), height.max(1));
    }
    let f = max_edge as f64 / long as f64;
    let w = ((width as f64 * f).round() as u32).clamp(1, max_edge);
    let h = ((height as f64 * f).round() as u32).clamp(1, max_edge);
    (w, h)
}

/// Packed RGB (3 bytes per pixel) of a raw frame, box-downscaled to `out_w` x `out_h`
/// (equal to the source size for a plain conversion).
pub fn to_rgb_scaled(raw: &RawFrame, out_w: u32, out_h: u32) -> Result<Vec<u8>, String> {
    raw.check()?;
    let (sw, sh) = (raw.width as usize, raw.height as usize);
    let (ow, oh) = (out_w.max(1) as usize, out_h.max(1) as usize);
    if ow > sw || oh > sh {
        return Err("capture: downscale target larger than the source".into());
    }
    let [ro, go, bo] = raw.format.rgb_offsets();
    let mut out = Vec::with_capacity(ow * oh * 3);
    if ow == sw && oh == sh {
        for y in 0..sh {
            let row = &raw.data[y * raw.stride..y * raw.stride + sw * BYTES_PER_PIXEL];
            for px in row.chunks_exact(BYTES_PER_PIXEL) {
                out.extend_from_slice(&[px[ro], px[go], px[bo]]);
            }
        }
        return Ok(out);
    }
    // Box filter: every output pixel averages the source pixels it covers.
    let xs: Vec<(usize, usize)> = (0..ow).map(|x| span(x, ow, sw)).collect();
    let mut acc = vec![[0u32; 3]; ow];
    for y in 0..oh {
        let (y0, y1) = span(y, oh, sh);
        acc.iter_mut().for_each(|a| *a = [0; 3]);
        for sy in y0..y1 {
            let row = &raw.data[sy * raw.stride..sy * raw.stride + sw * BYTES_PER_PIXEL];
            for (a, &(x0, x1)) in acc.iter_mut().zip(&xs) {
                for px in row[x0 * BYTES_PER_PIXEL..x1 * BYTES_PER_PIXEL].chunks_exact(BYTES_PER_PIXEL) {
                    a[0] += px[ro] as u32;
                    a[1] += px[go] as u32;
                    a[2] += px[bo] as u32;
                }
            }
        }
        for (a, &(x0, x1)) in acc.iter().zip(&xs) {
            let n = ((x1 - x0) * (y1 - y0)) as u32;
            out.extend_from_slice(&[((a[0] + n / 2) / n) as u8, ((a[1] + n / 2) / n) as u8, ((a[2] + n / 2) / n) as u8]);
        }
    }
    Ok(out)
}

/// Source range `[start, end)` covered by output index `i` of `n` over `len` source pixels.
fn span(i: usize, n: usize, len: usize) -> (usize, usize) {
    let a = i * len / n;
    let b = ((i + 1) * len / n).max(a + 1).min(len);
    (a, b)
}

/// Packed RGB to JPEG.
pub fn rgb_to_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err("capture: frame too large for JPEG".into());
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100))
        .encode(rgb, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| format!("capture: jpeg: {e}"))?;
    Ok(out)
}

/// Raw frame to JPEG with the long edge at most `max_edge`. Returns the bytes
/// and the encoded width and height (what `Frame.width/height` report).
pub fn to_jpeg(raw: &RawFrame, max_edge: u32, quality: u8) -> Result<(Vec<u8>, u32, u32), String> {
    let (w, h) = scaled_size(raw.width, raw.height, max_edge);
    let rgb = to_rgb_scaled(raw, w, h)?;
    Ok((rgb_to_jpeg(&rgb, w, h, quality)?, w, h))
}

/// Width and height from a JPEG's SOF marker; None if it isn't a JPEG.
pub fn jpeg_dimensions(jpeg: &[u8]) -> Option<(u32, u32)> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        let marker = jpeg[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        // SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
            let s = jpeg.get(i + 5..i + 9)?;
            let h = u16::from_be_bytes([s[0], s[1]]) as u32;
            let w = u16::from_be_bytes([s[2], s[3]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

/// Private mode: place the window stream's pixels on a black canvas that
/// shows `region` (global points), so pixels map to points the same way as a
/// full-screen frame. `window` is the window's rect in global points; the
/// scale is window buffer px per logical point. Everything outside the window
/// stays black, which is also the `plan.keep` mask.
pub fn compose_region(win: &RawFrame, window: [f64; 4], region: [f64; 4]) -> Result<RawFrame, String> {
    win.check()?;
    if window[2] <= 0.0 || region[2] <= 0.0 || region[3] <= 0.0 {
        return Err("capture: empty window or region".into());
    }
    let s = win.width as f64 / window[2];
    let cw = ((region[2] * s).round() as usize).max(1);
    let ch = ((region[3] * s).round() as usize).max(1);
    let ox = ((window[0] - region[0]) * s).round() as i64;
    let oy = ((window[1] - region[1]) * s).round() as i64;
    let stride = cw * BYTES_PER_PIXEL;
    let mut data = vec![0u8; stride * ch];
    for y in 0..win.height as i64 {
        let cy = oy + y;
        if cy < 0 || cy >= ch as i64 {
            continue;
        }
        let x0 = ox.max(0);
        let x1 = (ox + win.width as i64).min(cw as i64);
        if x1 <= x0 {
            continue;
        }
        let src = y as usize * win.stride + (x0 - ox) as usize * BYTES_PER_PIXEL;
        let n = (x1 - x0) as usize * BYTES_PER_PIXEL;
        let dst = cy as usize * stride + x0 as usize * BYTES_PER_PIXEL;
        data[dst..dst + n].copy_from_slice(&win.data[src..src + n]);
    }
    Ok(RawFrame { width: cw as u32, height: ch as u32, stride, format: win.format, data, at: win.at })
}
