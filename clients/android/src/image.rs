//! The screencap image pipeline: PNG decode to packed RGB, box downscale to
//! `max_edge`, 1/8 grayscale thumbnail, JPEG encode.
//!
//! Pure functions over bytes and pixels, so they run on fixtures on any OS.

use std::io::Cursor;

use crate::device::Thumb;

/// Packed RGB8 image (3 bytes per pixel, row-major, no padding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Decode a PNG (RGBA8 or RGB8, and grayscale/palette via the crate's
/// normalisation) to packed RGB, stripping alpha.
pub fn decode_png(bytes: &[u8]) -> Result<Image, String> {
    if bytes.is_empty() {
        return Err("image: empty png".to_string());
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("image: png header: {e}"))?;
    let need = reader.output_buffer_size().ok_or_else(|| "image: png too large".to_string())?;
    let mut buf = vec![0u8; need];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("image: png decode: {e}"))?;
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 {
        return Err("image: empty png".to_string());
    }
    let data = &buf[..info.buffer_size()];
    let rgb = match info.color_type {
        png::ColorType::Rgb => data.to_vec(),
        png::ColorType::Rgba => {
            let mut out = Vec::with_capacity((data.len() / 4) * 3);
            for px in data.chunks_exact(4) {
                out.extend_from_slice(&px[..3]);
            }
            out
        }
        png::ColorType::Grayscale => data.iter().flat_map(|&g| [g, g, g]).collect(),
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((data.len() / 2) * 3);
            for px in data.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0]]);
            }
            out
        }
        png::ColorType::Indexed => return Err("image: indexed png was not expanded".to_string()),
    };
    let expected = width as usize * height as usize * 3;
    if rgb.len() != expected {
        return Err(format!("image: decoded {} bytes, expected {expected}", rgb.len()));
    }
    Ok(Image { width, height, rgb })
}

/// Output size so the long edge is at most `max_edge`, keeping the aspect
/// ratio. Never upscales, never returns 0.
pub fn scaled_size(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let (w, h) = (width.max(1), height.max(1));
    let long = w.max(h);
    if max_edge == 0 || long <= max_edge {
        return (w, h);
    }
    let f = max_edge as f64 / long as f64;
    let sw = ((w as f64 * f).round() as u32).clamp(1, max_edge);
    let sh = ((h as f64 * f).round() as u32).clamp(1, max_edge);
    (sw, sh)
}

/// Box-filter downscale so the long edge is at most `max_edge`.
pub fn downscale(img: &Image, max_edge: u32) -> Image {
    let (tw, th) = scaled_size(img.width, img.height, max_edge);
    if tw == img.width && th == img.height {
        return img.clone();
    }
    let sw = img.width as usize;
    let sh = img.height as usize;
    let (ow, oh) = (tw as usize, th as usize);
    let xs: Vec<(usize, usize)> = (0..ow).map(|x| span(x, ow, sw)).collect();
    let mut out = Vec::with_capacity(ow * oh * 3);
    let mut acc = vec![[0u32; 3]; ow];
    for y in 0..oh {
        let (y0, y1) = span(y, oh, sh);
        acc.iter_mut().for_each(|a| *a = [0; 3]);
        for sy in y0..y1 {
            let row = &img.rgb[sy * sw * 3..(sy + 1) * sw * 3];
            for (a, &(x0, x1)) in acc.iter_mut().zip(&xs) {
                for px in row[x0 * 3..x1 * 3].chunks_exact(3) {
                    a[0] += px[0] as u32;
                    a[1] += px[1] as u32;
                    a[2] += px[2] as u32;
                }
            }
        }
        for (a, &(x0, x1)) in acc.iter().zip(&xs) {
            let n = ((x1 - x0) * (y1 - y0)) as u32;
            out.extend_from_slice(&[
                ((a[0] + n / 2) / n) as u8,
                ((a[1] + n / 2) / n) as u8,
                ((a[2] + n / 2) / n) as u8,
            ]);
        }
    }
    Image { width: tw, height: th, rgb: out }
}

/// Source range `[start, end)` covered by output index `i` of `n` over `len`
/// source pixels.
fn span(i: usize, n: usize, len: usize) -> (usize, usize) {
    let a = i * len / n;
    let b = ((i + 1) * len / n).max(a + 1).min(len);
    (a, b)
}

/// 1/8-scale grayscale thumbnail (box average of luminance).
pub fn thumb(img: &Image) -> Thumb {
    let tw = (img.width / 8).max(1);
    let th = (img.height / 8).max(1);
    let sw = img.width as usize;
    let sh = img.height as usize;
    let (tw, th) = (tw as usize, th as usize);
    let xs: Vec<(usize, usize)> = (0..tw).map(|x| span(x, tw, sw)).collect();
    let mut px = Vec::with_capacity(tw * th);
    for ty in 0..th {
        let (y0, y1) = span(ty, th, sh);
        for &(x0, x1) in &xs {
            let mut sum = 0u64;
            let mut n = 0u64;
            for y in y0..y1 {
                let row = &img.rgb[y * sw * 3..(y + 1) * sw * 3];
                for x in x0..x1 {
                    let p = &row[x * 3..x * 3 + 3];
                    sum += 299 * p[0] as u64 + 587 * p[1] as u64 + 114 * p[2] as u64;
                    n += 1000;
                }
            }
            px.push(((sum + n / 2) / n.max(1)) as u8);
        }
    }
    Thumb { w: tw as u32, h: th as u32, px }
}

/// Packed RGB to JPEG at `quality` (1..=100).
pub fn to_jpeg(img: &Image, quality: u8) -> Result<Vec<u8>, String> {
    if img.width == 0 || img.height == 0 {
        return Err("image: empty image".to_string());
    }
    if img.width > u16::MAX as u32 || img.height > u16::MAX as u32 {
        return Err("image: frame too large for JPEG".to_string());
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100))
        .encode(&img.rgb, img.width as u16, img.height as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| format!("image: jpeg: {e}"))?;
    Ok(out)
}
