mod capture_support;

use capture_support::{jpeg_size, png_rgb, png_rgba};
use freefall_android::image::{Image, decode_png, downscale, scaled_size, thumb, to_jpeg};

#[test]
fn decode_rgb_png_matches_pixels() {
    let rgb = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
    let png = png_rgb(2, 2, &rgb);
    let img = decode_png(&png).expect("rgb decode");
    assert_eq!((img.width, img.height), (2, 2));
    assert_eq!(img.rgb, rgb);
}

#[test]
fn decode_rgba_png_strips_alpha() {
    let rgba = vec![
        10, 20, 30, 255, 40, 50, 60, 128, 70, 80, 90, 0, 100, 110, 120, 255,
    ];
    let png = png_rgba(2, 2, &rgba);
    let img = decode_png(&png).expect("rgba decode");
    assert_eq!((img.width, img.height), (2, 2));
    assert_eq!(img.rgb, vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]);
}

#[test]
fn decode_rejects_garbage_and_empty() {
    assert!(decode_png(&[]).is_err());
    assert!(decode_png(b"not a png").is_err());
    let mut truncated = png_rgb(2, 2, &[0u8; 12]);
    truncated.truncate(truncated.len() / 2);
    assert!(decode_png(&truncated).is_err());
}

#[test]
fn scaled_size_keeps_long_edge_and_aspect() {
    assert_eq!(scaled_size(2560, 1600, 1568), (1568, 980));
    assert_eq!(scaled_size(1080, 1920, 1568), (882, 1568));
    // Never upscales; a zero max ignores the limit.
    assert_eq!(scaled_size(640, 480, 1568), (640, 480));
    assert_eq!(scaled_size(2560, 1600, 0), (2560, 1600));
}

#[test]
fn downscale_box_averages_source_pixels() {
    // 2x2: red, green / blue, white -> one grey-ish pixel.
    let img = Image { width: 2, height: 2, rgb: vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255] };
    let small = downscale(&img, 1);
    assert_eq!((small.width, small.height), (1, 1));
    // r=(255+0+0+255)/4=128, g=(0+255+0+255)/4=128, b=(0+0+255+255)/4=128
    assert_eq!(small.rgb, vec![128, 128, 128]);
}

#[test]
fn downscale_to_target_size_and_noop_when_small() {
    let rgb = vec![200u8; 64 * 32 * 3];
    let img = Image { width: 64, height: 32, rgb };
    let same = downscale(&img, 1568);
    assert_eq!(same, img);
    let half = downscale(&img, 32);
    assert_eq!((half.width, half.height), (32, 16));
    assert_eq!(half.rgb.len(), 32 * 16 * 3);
    assert!(half.rgb.iter().all(|&v| v == 200));
}

#[test]
fn thumb_is_eighth_scale_grayscale_luminance() {
    let white = Image { width: 80, height: 40, rgb: vec![255; 80 * 40 * 3] };
    let t = thumb(&white);
    assert_eq!((t.w, t.h), (10, 5));
    assert_eq!(t.px.len(), 50);
    assert!(t.px.iter().all(|&v| v == 255));

    let red = Image { width: 16, height: 16, rgb: [255u8, 0, 0].repeat(256) };
    let t = thumb(&red);
    assert_eq!((t.w, t.h), (2, 2));
    // 0.299 * 255 ~= 76
    assert!(t.px.iter().all(|&v| v == 76));

    // Device-sized: 1080x1920 -> 135x240.
    let big = Image { width: 1080, height: 1920, rgb: vec![0; 1080 * 1920 * 3] };
    let t = thumb(&big);
    assert_eq!((t.w, t.h), (135, 240));
    assert!(t.px.iter().all(|&v| v == 0));
}

#[test]
fn to_jpeg_encodes_dims_and_signature() {
    let img = Image { width: 100, height: 50, rgb: vec![120; 100 * 50 * 3] };
    let jpeg = to_jpeg(&img, 80).expect("jpeg");
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(jpeg_size(&jpeg), Some((100, 50)));
    assert!(to_jpeg(&Image { width: 0, height: 0, rgb: Vec::new() }, 80).is_err());
}
