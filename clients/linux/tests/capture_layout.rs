//! Display ids, scale, output names and the Private stream-to-window match.
#![cfg(target_os = "linux")]

use freefall_linux::capture::layout::{self, MonitorGeom};

fn m(x: i32, y: i32, w: i32, h: i32, bw: Option<u32>) -> MonitorGeom {
    MonitorGeom { position: (x, y), size: (w, h), buffer_width: bw }
}

#[test]
fn ids_follow_position_and_scale_is_buffer_over_logical() {
    // Portal order: right monitor first, then a scaled left one, then one below.
    let streams = [m(1920, 0, 2560, 1440, Some(2560)), m(0, 0, 1536, 864, Some(1920)), m(0, 1080, 1920, 1080, None)];
    assert_eq!(layout::monitor_order(&streams), vec![1, 2, 0]);
    let laid = layout::layout(&streams);
    let ids: Vec<(usize, u32)> = laid.iter().map(|(i, d)| (*i, d.id)).collect();
    assert_eq!(ids, vec![(1, 1), (2, 2), (0, 3)]);
    let d1 = &laid[0].1;
    assert_eq!((d1.origin, d1.width_pt, d1.height_pt), ([0.0, 0.0], 1536.0, 864.0));
    assert!((d1.scale - 1.25).abs() < 1e-9);
    assert_eq!(laid[1].1.scale, 1.0, "unknown buffer size: scale 1");
    assert_eq!(laid[2].1.origin, [1920.0, 0.0]);
}

#[test]
fn negative_origins_sort_first() {
    let streams = [m(0, 0, 1920, 1080, None), m(-1280, 200, 1280, 1024, None)];
    let laid = layout::layout(&streams);
    assert_eq!(laid[0].1.origin, [-1280.0, 200.0]);
    assert_eq!(laid[0].1.id, 1);
}

const KSCREEN: &str = r#"{"outputs":[
 {"name":"HDMI-A-1","enabled":true,"connected":true,"pos":{"x":1536,"y":0},"size":{"width":1080,"height":1920},"scale":1,"rotation":2},
 {"name":"eDP-1","enabled":true,"connected":true,"pos":{"x":0,"y":0},"size":{"width":1920,"height":1080},"scale":1.25,"rotation":1},
 {"name":"DP-2","enabled":false,"connected":true,"pos":{"x":0,"y":0},"size":{"width":800,"height":600},"scale":1,"rotation":1}
]}"#;

#[test]
fn kscreen_outputs_and_names() {
    let outs = layout::parse_kscreen(KSCREEN);
    assert_eq!(outs.len(), 2, "disabled output dropped");
    assert_eq!(outs[0].name, "eDP-1");
    assert_eq!(outs[0].rect, [0.0, 0.0, 1536.0, 864.0]);
    assert_eq!(outs[1].rect, [1536.0, 0.0, 1920.0, 1080.0], "rotated: width and height swap");
    let streams = [m(1536, 0, 1920, 1080, None), m(0, 0, 1536, 864, None), m(5000, 0, 100, 100, None)];
    let displays: Vec<_> = layout::layout(&streams).into_iter().map(|(_, d)| d).collect();
    assert_eq!(
        layout::names_by_position(&displays, &outs),
        vec![(1, "eDP-1".to_string()), (2, "HDMI-A-1".to_string()), (3, "screen-3".to_string())]
    );
    assert!(layout::parse_kscreen("not json").is_empty());
    let ds = layout::displays_from_outputs(&outs);
    assert_eq!((ds[0].id, ds[0].scale), (1, 1.25));
}

#[test]
fn private_size_match_within_two_px() {
    let target = [[648.0, 520.0], [400.0, 300.0]];
    assert_eq!(layout::match_stream_window((648, 520), &target), Some(0));
    assert_eq!(layout::match_stream_window((650, 518), &target), Some(0), "±2 px");
    assert_eq!(layout::match_stream_window((401, 299), &target), Some(1));
    assert_eq!(layout::match_stream_window((651, 520), &target), None, "3 px off: fail closed");
    assert_eq!(layout::match_stream_window((1920, 1080), &target), None, "picked another app's window");
    assert_eq!(layout::match_stream_window((648, 520), &[]), None);
    // The closest wins when two are in tolerance.
    assert_eq!(layout::match_stream_window((401, 301), &[[403.0, 301.0], [401.0, 300.0]]), Some(1));
}

#[test]
fn logical_size_candidates_from_buffer() {
    assert_eq!(layout::logical_candidates((810, 650), &[1.0, 1.25, 1.0]), vec![(810, 650), (648, 520)]);
    // A HiDPI window stream (no portal size) matches its logical KWin rect.
    let c = layout::logical_candidates((1296, 1040), &[1.0, 2.0]);
    assert_eq!(c.iter().find_map(|c| layout::match_stream_window(*c, &[[648.0, 520.0]])), Some(0));
    assert!(layout::logical_candidates((10, 10), &[0.0, -1.0]).is_empty());
}

#[test]
fn x11_capture_is_a_stub_error() {
    let e = freefall_linux::capture::x11::open().unwrap_err();
    assert!(e.contains("X11 capture is not built yet"), "{e}");
}
