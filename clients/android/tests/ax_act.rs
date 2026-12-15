mod uitree_helpers;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use freefall_android::ax::{AndroidAx, map_roots, match_element};
use freefall_android::device::{CachedTree, fingerprint};
use freefall_android::input::{self, InputCall};
use freefall_android::uitree::{parse_hierarchy, spawn_worker};
use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::AxNode;
use freefall_client_core::protocol::AxElement;
use uitree_helpers::{
    FakeRunner, current_fp, device, device_with_runner, fixture, fixture_bytes, set_frame_map, set_screen,
};

fn flatten(nodes: &[AxNode]) -> Vec<AxNode> {
    fn walk(n: &AxNode, out: &mut Vec<AxNode>) {
        out.push(n.clone());
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    for n in nodes {
        walk(n, &mut out);
    }
    out
}

fn element_from(ax: &AxNode) -> AxElement {
    AxElement {
        n: Some(1),
        role: ax.role.clone(),
        title: ax.title.clone(),
        label: ax.label.clone(),
        placeholder: ax.placeholder.clone(),
        id: ax.id.clone(),
        value: ax.value.clone(),
        enabled: Some(ax.enabled),
        x: ax.rect[0],
        y: ax.rect[1],
        w: ax.rect[2],
        h: ax.rect[3],
    }
}

fn mapped_controls(binding: freefall_client_core::privacy::TargetBinding) -> Vec<AxNode> {
    let roots = parse_hierarchy(&fixture("controls.xml")).unwrap();
    map_roots(
        &roots,
        binding,
        "com.example.controls/MainActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    )
}

#[test]
fn tree_returns_only_fingerprint_matching_cache() {
    let runner = FakeRunner::new(|_, _| Ok(Vec::new()));
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    set_frame_map(&dev, (1080, 1920), (540, 960));
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let fp = current_fp(&dev);
    {
        let mut shared = dev.shared();
        shared.tree = Some(CachedTree {
            fingerprint: fp,
            focus: "com.example.settings/SettingsActivity".into(),
            at: Instant::now(),
            roots,
        });
    }
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(300));
    let started = Instant::now();
    let tree = ax
        .tree(dev.binding, [0.0, 0.0, 1080.0, 1920.0], [540, 960])
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(!tree.is_empty());
    let field = flatten(&tree)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("search_field"))
        .unwrap();
    assert_eq!(field.rect, [20, 70, 500, 50]);
    assert_eq!(field.owner, Some(dev.binding));
}

#[test]
fn tree_waits_then_returns_empty_for_stale_fingerprint() {
    let runner = FakeRunner::new(|_, _| Ok(Vec::new()));
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let fp = current_fp(&dev);
    {
        let mut shared = dev.shared();
        shared.tree = Some(CachedTree {
            fingerprint: fp,
            focus: "com.example.settings/SettingsActivity".into(),
            at: Instant::now(),
            roots,
        });
    }
    // Screen changed: old tree must never be returned.
    set_screen(&dev, "com.example.settings/SettingsActivity", 200);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(120));
    let started = Instant::now();
    let tree = ax
        .tree(dev.binding, [0.0, 0.0, 1080.0, 1920.0], [1080, 1920])
        .unwrap();
    let waited = started.elapsed();
    assert!(tree.is_empty());
    assert!(waited >= Duration::from_millis(100), "waited {waited:?}");
    assert!(waited < Duration::from_millis(700), "waited {waited:?}");
}

#[test]
fn tree_returns_empty_immediately_for_another_target() {
    let runner = FakeRunner::new(|_, _| Ok(Vec::new()));
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_secs(1));
    let other = freefall_client_core::privacy::TargetBinding {
        pid: dev.binding.pid.wrapping_add(1),
        start_time: dev.binding.start_time,
    };
    let started = Instant::now();
    let tree = ax
        .tree(other, [0.0, 0.0, 1080.0, 1920.0], [1080, 1920])
        .unwrap();
    assert!(tree.is_empty());
    assert!(started.elapsed() < Duration::from_millis(200));
}

#[test]
fn tree_waits_for_the_background_worker_to_fill_the_cache() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner.clone());
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let worker = spawn_worker(dev.clone());
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(1500));
    let tree = ax
        .tree(dev.binding, [0.0, 0.0, 1080.0, 1920.0], [1080, 1920])
        .unwrap();
    assert!(!tree.is_empty());
    assert_eq!(runner.call_count(), 1);
    drop(worker);
}

#[test]
fn tree_refreshes_on_demand_within_wait_for_a_slow_dump() {
    let runner = FakeRunner::new(|_, _| {
        std::thread::sleep(Duration::from_millis(2500));
        Ok(fixture_bytes("settings.xml"))
    });
    // A separate serial keeps its dump lock from blocking other tests.
    let dev = device_with_runner(runner.clone(), "slow-dump:5555");
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    set_frame_map(&dev, (1080, 1920), (540, 960));
    let mut ax = AndroidAx::new(dev.clone());
    let started = Instant::now();
    let tree = ax
        .tree(dev.binding, [0.0, 0.0, 1080.0, 1920.0], [540, 960])
        .unwrap();
    let waited = started.elapsed();
    assert!(!tree.is_empty());
    assert!(waited >= Duration::from_millis(2400), "waited {waited:?}");
    assert!(waited < Duration::from_secs(4), "waited {waited:?}");
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn match_element_checks_attributes_and_rect_tolerance() {
    let binding = freefall_client_core::privacy::TargetBinding {
        pid: 1,
        start_time: 2,
    };
    let roots = parse_hierarchy(&fixture("controls.xml")).unwrap();
    let mapped = mapped_controls(binding);
    let ok = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("ok"))
        .unwrap();
    assert_eq!(ok.rect, [100, 100, 200, 100]);

    let mut el = element_from(&ok);
    let (node, _) = match_element(
        &roots,
        &el,
        "com.example.controls/MainActivity",
        binding,
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    )
    .unwrap();
    assert_eq!(node.res_id, "com.example.controls:id/ok");

    el.x += 2;
    el.y -= 2;
    assert!(
        match_element(
            &roots,
            &el,
            "com.example.controls/MainActivity",
            binding,
            [0.0, 0.0, 1080.0, 1920.0],
            [1080, 1920],
        )
        .is_some()
    );

    el.x += 2; // 4 px off the real rect
    assert!(
        match_element(
            &roots,
            &el,
            "com.example.controls/MainActivity",
            binding,
            [0.0, 0.0, 1080.0, 1920.0],
            [1080, 1920],
        )
        .is_none()
    );

    let mut wrong = element_from(&ok);
    wrong.role = "text".into();
    assert!(
        match_element(
            &roots,
            &wrong,
            "com.example.controls/MainActivity",
            binding,
            [0.0, 0.0, 1080.0, 1920.0],
            [1080, 1920],
        )
        .is_none()
    );
}

#[test]
fn match_element_uses_frame_scaling_for_rect_tolerance() {
    let binding = freefall_client_core::privacy::TargetBinding {
        pid: 1,
        start_time: 2,
    };
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    // Half-size frame: device [40,140][1040,240] becomes [20,70][520,120].
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [540, 960],
    );
    let field = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("search_field"))
        .unwrap();
    assert_eq!(field.rect, [20, 70, 500, 50]);
    let el = element_from(&field);
    let (node, _) = match_element(
        &roots,
        &el,
        "com.example.settings/SettingsActivity",
        binding,
        [0.0, 0.0, 1080.0, 1920.0],
        [540, 960],
    )
    .unwrap();
    assert_eq!(node.res_id, "com.example.settings:id/search_field");
}

#[test]
fn act_does_a_fresh_dump_and_returns_stale_target_when_missing() {
    let runner = FakeRunner::new(|_, _| Ok(b"<hierarchy rotation=\"0\"></hierarchy>".to_vec()));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.controls/MainActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    // A matching cached tree exists, but act must still dump fresh and fail.
    let roots = parse_hierarchy(&fixture("controls.xml")).unwrap();
    let fp = current_fp(&dev);
    {
        let mut shared = dev.shared();
        shared.tree = Some(CachedTree {
            fingerprint: fp,
            focus: "com.example.controls/MainActivity".into(),
            at: Instant::now(),
            roots,
        });
    }
    let ok = flatten(&mapped_controls(binding))
        .into_iter()
        .find(|n| n.id.as_deref() == Some("ok"))
        .unwrap();
    let el = element_from(&ok);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let err = ax.act(binding, &el, &AxAction::Press).unwrap_err();
    assert_eq!(err, "stale_target");
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn act_refuses_focus_on_a_non_editable_node_without_touching_input() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("controls.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.controls/MainActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let plain = flatten(&mapped_controls(binding))
        .into_iter()
        .find(|n| n.id.as_deref() == Some("plain"))
        .unwrap();
    let el = element_from(&plain);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let err = ax.act(binding, &el, &AxAction::Focus).unwrap_err();
    assert_eq!(err, "unsupported_on_android");
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn act_refuses_insert_into_password_without_touching_input() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("password.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.login/LoginActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let roots = parse_hierarchy(&fixture("password.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.login/LoginActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let pw = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("password"))
        .unwrap();
    assert!(pw.secure);
    let el = element_from(&pw);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let err = ax
        .act(binding, &el, &AxAction::Insert("x".into()))
        .unwrap_err();
    assert_eq!(err, "unsupported_on_android");
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn act_rejects_another_target_before_dumping() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("controls.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.controls/MainActivity", 10);
    let other = freefall_client_core::privacy::TargetBinding {
        pid: binding.pid.wrapping_add(9),
        start_time: binding.start_time,
    };
    let mut ax = AndroidAx::new(dev.clone());
    let el = AxElement::default();
    assert_eq!(
        ax.act(other, &el, &AxAction::Press).unwrap_err(),
        "stale_target"
    );
    assert_eq!(runner.call_count(), 0);
}

#[test]
fn act_dumps_fresh_for_every_call() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let runner = FakeRunner::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(b"<hierarchy rotation=\"0\"></hierarchy>".to_vec())
    });
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.login/LoginActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let el = AxElement {
        n: Some(1),
        role: "button".into(),
        title: Some("Nope".into()),
        enabled: Some(true),
        x: 0,
        y: 0,
        w: 10,
        h: 10,
        ..Default::default()
    };
    let mut ax = AndroidAx::new(dev.clone());
    for _ in 0..2 {
        assert_eq!(
            ax.act(binding, &el, &AxAction::Press).unwrap_err(),
            "stale_target"
        );
    }
    assert_eq!(runner.call_count(), 2);
}

#[test]
fn act_press_taps_node_centre_with_node_and_returns_ax_press() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("controls.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.controls/MainActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let ok = flatten(&mapped_controls(binding))
        .into_iter()
        .find(|n| n.id.as_deref() == Some("ok"))
        .unwrap();
    let el = element_from(&ok);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    assert_eq!(ax.act(binding, &el, &AxAction::Press).unwrap(), "ax-press");
    assert_eq!(runner.call_count(), 1);
    let calls = input::take_calls();
    assert_eq!(calls.len(), 1);
    match &calls[0].call {
        InputCall::Tap { x, y, node } => {
            assert_eq!((*x, *y), (200, 150));
            let node = node.as_ref().expect("node passed to safe_tap");
            assert_eq!(node.res_id, "com.example.controls:id/ok");
            assert_eq!(node.class, "android.widget.Button");
            assert_eq!(node.bounds, [100, 100, 300, 200]);
        }
        other => panic!("expected tap, got {other:?}"),
    }
}

#[test]
fn act_focus_on_editable_node_taps_and_returns_ax_focus() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let field = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("search_field"))
        .unwrap();
    let el = element_from(&field);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    assert_eq!(ax.act(binding, &el, &AxAction::Focus).unwrap(), "ax-focus");
    let calls = input::take_calls();
    assert_eq!(calls.len(), 1);
    match &calls[0].call {
        InputCall::Tap { x, y, node } => {
            assert_eq!((*x, *y), (540, 190));
            let node = node.as_ref().expect("node passed to safe_tap");
            assert_eq!(node.res_id, "com.example.settings:id/search_field");
        }
        other => panic!("expected tap, got {other:?}"),
    }
}

#[test]
fn act_insert_taps_waits_then_types_exact_text_and_returns_ax_insert() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let field = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("search_field"))
        .unwrap();
    let el = element_from(&field);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let text = "a B & c";
    assert_eq!(
        ax.act(binding, &el, &AxAction::Insert(text.into())).unwrap(),
        "ax-insert"
    );
    let calls = input::take_calls();
    assert_eq!(calls.len(), 2);
    match &calls[0].call {
        InputCall::Tap { x, y, node } => {
            assert_eq!((*x, *y), (540, 190));
            assert_eq!(
                node.as_ref().map(|n| n.res_id.as_str()),
                Some("com.example.settings:id/search_field")
            );
        }
        other => panic!("expected tap first, got {other:?}"),
    }
    match &calls[1].call {
        InputCall::Text { text: got } => assert_eq!(got, text),
        other => panic!("expected text second, got {other:?}"),
    }
    let gap = calls[1].at.duration_since(calls[0].at);
    assert!(gap >= Duration::from_millis(150), "gap was {gap:?}");
}

#[test]
fn act_passes_safe_tap_refusal_up_unchanged() {
    input::fail_next_tap("deny_label: \"Send\"");
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("controls.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.controls/MainActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let ok = flatten(&mapped_controls(binding))
        .into_iter()
        .find(|n| n.id.as_deref() == Some("ok"))
        .unwrap();
    let el = element_from(&ok);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let err = ax.act(binding, &el, &AxAction::Press).unwrap_err();
    assert_eq!(err, "deny_label: \"Send\"");
    let calls = input::take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(calls[0].call, InputCall::Tap { .. }));
}

#[test]
fn act_insert_tap_refusal_never_calls_safe_text() {
    input::fail_next_tap("stale_target");
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner.clone());
    let binding = dev.binding;
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    set_frame_map(&dev, (1080, 1920), (1080, 1920));
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let field = flatten(&mapped)
        .into_iter()
        .find(|n| n.id.as_deref() == Some("search_field"))
        .unwrap();
    let el = element_from(&field);
    let mut ax = AndroidAx::with_wait(dev.clone(), Duration::from_millis(20));
    let err = ax
        .act(binding, &el, &AxAction::Insert("secret".into()))
        .unwrap_err();
    assert_eq!(err, "stale_target");
    let calls = input::take_calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(calls[0].call, InputCall::Tap { .. }));
}

#[test]
fn cached_tree_test_helper_pins_fingerprint_consistency() {
    let focus = "com.example.controls/MainActivity";
    let a = uitree_helpers::thumb(0x00);
    let b = uitree_helpers::thumb(0x20);
    assert_ne!(fingerprint(focus, &a), fingerprint(focus, &b));
}
