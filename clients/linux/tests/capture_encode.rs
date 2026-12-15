//! Pixel formats, stride padding, downscale sizes and JPEG output.
#![cfg(target_os = "linux")]

use std::time::Instant;

use freefall_linux::capture::encode::{self, PixelFormat, RawFrame};

/// A frame whose pixel (x, y) has R = x*10, G = y*10, B = 7, written in
/// `fmt`'s byte order, with `pad` extra bytes at the end of every row.
fn frame(fmt: PixelFormat, w: u32, h: u32, pad: usize) -> RawFrame {
    let stride = w as usize * 4 + pad;
    let mut data = vec![0xEEu8; stride * h as usize];
    let [ro, go, bo] = fmt.rgb_offsets();
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = y * stride + x * 4;
            for i in 0..4 {
                data[p + i] = 0x55; // the padding / alpha byte
            }
            data[p + ro] = (x * 10) as u8;
            data[p + go] = (y * 10) as u8;
            data[p + bo] = 7;
        }
    }
    RawFrame { width: w, height: h, stride, format: fmt, data, at: Instant::now() }
}

#[test]
fn converts_all_six_formats_with_stride_padding() {
    for fmt in PixelFormat::ALL {
        for pad in [0, 12] {
            let raw = frame(fmt, 5, 3, pad);
            let rgb = encode::to_rgb_scaled(&raw, 5, 3).unwrap();
            assert_eq!(rgb.len(), 5 * 3 * 3);
            for y in 0..3 {
                for x in 0..5 {
                    let i = (y * 5 + x) * 3;
                    assert_eq!(&rgb[i..i + 3], &[(x * 10) as u8, (y * 10) as u8, 7], "{fmt:?} pad {pad} at {x},{y}");
                }
            }
        }
    }
}

#[test]
fn byte_orders_match_spa_names() {
    assert_eq!(PixelFormat::BGRx.rgb_offsets(), [2, 1, 0]);
    assert_eq!(PixelFormat::BGRA.rgb_offsets(), [2, 1, 0]);
    assert_eq!(PixelFormat::RGBx.rgb_offsets(), [0, 1, 2]);
    assert_eq!(PixelFormat::RGBA.rgb_offsets(), [0, 1, 2]);
    assert_eq!(PixelFormat::xRGB.rgb_offsets(), [1, 2, 3]);
    assert_eq!(PixelFormat::xBGR.rgb_offsets(), [3, 2, 1]);
}

#[test]
fn short_buffers_and_strides_are_refused() {
    let mut raw = frame(PixelFormat::BGRx, 4, 4, 0);
    raw.data.truncate(raw.data.len() - 1);
    assert!(encode::to_rgb_scaled(&raw, 4, 4).is_err());
    let mut raw = frame(PixelFormat::BGRx, 4, 4, 0);
    raw.stride = 15;
    assert!(encode::to_rgb_scaled(&raw, 4, 4).is_err());
    // The last row needs no padding after it.
    let mut raw = frame(PixelFormat::BGRx, 4, 4, 8);
    raw.data.truncate(raw.stride * 3 + 16);
    assert!(encode::to_rgb_scaled(&raw, 4, 4).is_ok());
}

#[test]
fn downscale_sizes() {
    assert_eq!(encode::scaled_size(1920, 1080, 1568), (1568, 882));
    assert_eq!(encode::scaled_size(2560, 1440, 1568), (1568, 882));
    assert_eq!(encode::scaled_size(1080, 1920, 1568), (882, 1568));
    assert_eq!(encode::scaled_size(3840, 2160, 1568), (1568, 882));
    assert_eq!(encode::scaled_size(1280, 800, 1568), (1280, 800), "never upscales");
    assert_eq!(encode::scaled_size(1568, 10, 1568), (1568, 10));
    assert_eq!(encode::scaled_size(10000, 1, 1568), (1568, 1), "never 0");
    assert_eq!(encode::scaled_size(640, 480, 0), (640, 480), "0 = no limit");
}

#[test]
fn box_filter_averages_blocks() {
    // 4x2 BGRx: left half black, right half white -> 2x1 = black, white.
    let mut raw = frame(PixelFormat::BGRx, 4, 2, 4);
    for y in 0..2 {
        for x in 0..4 {
            let p = y * raw.stride + x * 4;
            let v = if x >= 2 { 255 } else { 0 };
            raw.data[p..p + 3].copy_from_slice(&[v, v, v]);
        }
    }
    assert_eq!(encode::to_rgb_scaled(&raw, 2, 1).unwrap(), vec![0, 0, 0, 255, 255, 255]);
    // Uneven: 3 -> 2 columns still covers every source pixel.
    let raw = frame(PixelFormat::RGBx, 3, 1, 0);
    let rgb = encode::to_rgb_scaled(&raw, 2, 1).unwrap();
    assert_eq!(rgb.len(), 6);
    assert!(encode::to_rgb_scaled(&raw, 4, 1).is_err(), "no upscaling");
}

#[test]
fn jpeg_header_parses_back_to_the_encoded_size() {
    for (w, h, max) in [(1920, 1080, 1568), (300, 200, 1568), (2000, 3000, 1000)] {
        let raw = frame(PixelFormat::xRGB, w, h, 16);
        let (jpeg, ew, eh) = encode::to_jpeg(&raw, max, 80).unwrap();
        assert_eq!((ew, eh), encode::scaled_size(w, h, max));
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        assert_eq!(encode::jpeg_dimensions(&jpeg), Some((ew, eh)));
    }
    assert_eq!(encode::jpeg_dimensions(b"not a jpeg"), None);
}

#[test]
fn private_canvas_puts_the_window_on_black_padding() {
    // A 4x2 window at (10, 20) in a region starting at (8, 18) of 8x6 points, scale 1.
    let win = frame(PixelFormat::BGRx, 4, 2, 4);
    let canvas = encode::compose_region(&win, [10.0, 20.0, 4.0, 2.0], [8.0, 18.0, 8.0, 6.0]).unwrap();
    assert_eq!((canvas.width, canvas.height), (8, 6));
    let rgb = encode::to_rgb_scaled(&canvas, 8, 6).unwrap();
    let px = |x: usize, y: usize| &rgb[(y * 8 + x) * 3..(y * 8 + x) * 3 + 3];
    assert_eq!(px(0, 0), &[0, 0, 0]);
    assert_eq!(px(1, 1), &[0, 0, 0]);
    assert_eq!(px(2, 2), &[0, 0, 7], "window pixel (0,0)");
    assert_eq!(px(5, 3), &[30, 10, 7], "window pixel (3,1)");
    assert_eq!(px(6, 3), &[0, 0, 0]);
    assert_eq!(px(2, 4), &[0, 0, 0]);
    // Scale 2: a 8x4 buffer for a 4x2 pt window doubles the canvas.
    let win2 = frame(PixelFormat::RGBA, 8, 4, 0);
    let c2 = encode::compose_region(&win2, [10.0, 20.0, 4.0, 2.0], [8.0, 18.0, 8.0, 6.0]).unwrap();
    assert_eq!((c2.width, c2.height), (16, 12));
    // A window partly outside the region is clipped, not an error.
    let c3 = encode::compose_region(&win, [6.0, 20.0, 4.0, 2.0], [8.0, 18.0, 8.0, 6.0]).unwrap();
    assert_eq!((c3.width, c3.height), (8, 6));
}
