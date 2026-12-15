mod uitree_helpers;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use freefall_android::device::fingerprint;
use freefall_android::uitree::{current_fingerprint, refresh_tree, spawn_worker};
use uitree_helpers::{FakeRunner, device, device_with_runner, fixture_bytes, set_screen};

fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    cond()
}

#[test]
fn worker_dumps_on_screen_change_and_keeps_cache_keyed_by_fingerprint() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner.clone());
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let worker = spawn_worker(dev.clone());

    assert!(wait_until(Duration::from_secs(3), || {
        dev.shared().tree.is_some()
    }));
    let first_fp = current_fingerprint(&dev).unwrap().0;
    {
        let shared = dev.shared();
        let tree = shared.tree.as_ref().unwrap();
        assert_eq!(tree.fingerprint, first_fp);
        assert_eq!(tree.focus, "com.example.settings/SettingsActivity");
        assert_eq!(tree.roots.len(), 1);
    }
    let calls_after_first = runner.call_count();
    assert_eq!(calls_after_first, 1);

    // Unchanged screen: the worker stays idle.
    thread::sleep(Duration::from_millis(250));
    assert_eq!(runner.call_count(), calls_after_first);

    // New thumbnail: a new fingerprint and a new dump.
    set_screen(&dev, "com.example.settings/SettingsActivity", 200);
    assert!(wait_until(Duration::from_secs(3), || {
        let fp = current_fingerprint(&dev).unwrap().0;
        dev.shared()
            .tree
            .as_ref()
            .is_some_and(|t| t.fingerprint == fp)
    }));
    assert_eq!(runner.call_count(), calls_after_first + 1);
    drop(worker);
}

#[test]
fn changing_screen_does_not_cause_back_to_back_dumps() {
    let runner = FakeRunner::new(|_, _| {
        thread::sleep(Duration::from_millis(60));
        Ok(fixture_bytes("settings.xml"))
    });
    let dev = device(runner.clone());
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let worker = spawn_worker(dev.clone());
    for i in 0..8u8 {
        thread::sleep(Duration::from_millis(50));
        set_screen(&dev, "com.example.settings/SettingsActivity", 20 + i * 10);
    }
    let during = runner.call_count();
    assert!(during <= 1, "changing screen caused {during} dumps");
    assert!(wait_until(Duration::from_secs(3), || {
        let fp = current_fingerprint(&dev).unwrap().0;
        dev.shared()
            .tree
            .as_ref()
            .is_some_and(|t| t.fingerprint == fp)
    }));
    assert!(runner.call_count() <= during + 1);
    drop(worker);
}

#[test]
fn offline_dump_error_backs_off_instead_of_retrying_every_500ms() {
    let times = Arc::new(Mutex::new(Vec::new()));
    let recorded = times.clone();
    let runner = FakeRunner::new(move |_, _| {
        recorded.lock().unwrap().push(Instant::now());
        Err("adb offline".into())
    });
    let dev = device(runner.clone());
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let worker = spawn_worker(dev.clone());
    assert!(wait_until(Duration::from_secs(3), || runner.call_count() >= 1));
    assert!(wait_until(Duration::from_millis(1800), || {
        runner.call_count() >= 2
    }));
    let times = times.lock().unwrap().clone();
    assert!(times.len() >= 2);
    let gap = times[1].duration_since(times[0]);
    assert!(gap >= Duration::from_millis(900), "retry gap was {gap:?}");
    assert!(gap < Duration::from_millis(1600), "retry gap was {gap:?}");
    assert_eq!(runner.call_count(), 2, "offline should be backing off");
    drop(worker);
}

#[test]
fn refresh_tree_discards_a_dump_when_screen_changed_during_it() {
    let runner = FakeRunner::new(|_, _| {
        thread::sleep(Duration::from_millis(120));
        Ok(fixture_bytes("settings.xml"))
    });
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let d = dev.clone();
    let handle = thread::spawn(move || refresh_tree(&d));
    thread::sleep(Duration::from_millis(40));
    set_screen(&dev, "com.example.settings/SettingsActivity", 240);
    let result = handle.join().unwrap();
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("screen changed"));
    assert!(dev.shared().tree.is_none());
}

#[test]
fn refresh_tree_ignores_a_status_bar_only_change_during_dump() {
    let runner = FakeRunner::new(|_, _| {
        thread::sleep(Duration::from_millis(120));
        Ok(fixture_bytes("settings.xml"))
    });
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let d = dev.clone();
    let handle = thread::spawn(move || refresh_tree(&d));
    thread::sleep(Duration::from_millis(40));
    {
        let mut sh = dev.shared();
        let thumb = sh.last_thumb.as_mut().unwrap();
        for px in &mut thumb.px[..thumb.w as usize] {
            *px = 250; // only the top status-bar row changes
        }
    }
    let result = handle.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(dev.shared().tree.is_some());
}

#[test]
fn refresh_tree_stores_matching_tree() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner);
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let tree = refresh_tree(&dev).unwrap();
    assert_eq!(tree.fingerprint, current_fingerprint(&dev).unwrap().0);
    assert_eq!(tree.focus, "com.example.settings/SettingsActivity");
    let shared = dev.shared();
    assert!(shared.tree.is_some());
    drop(shared);
}

#[test]
fn concurrent_refresh_tree_calls_dump_once() {
    let runner = FakeRunner::new(|_, _| {
        thread::sleep(Duration::from_millis(150));
        Ok(fixture_bytes("settings.xml"))
    });
    // A separate serial keeps its dump lock from blocking other tests.
    let dev = device_with_runner(runner.clone(), "concurrent-refresh:5555");
    set_screen(&dev, "com.example.settings/SettingsActivity", 10);
    let d1 = dev.clone();
    let h1 = thread::spawn(move || refresh_tree(&d1));
    thread::sleep(Duration::from_millis(30));
    let d2 = dev.clone();
    let h2 = thread::spawn(move || refresh_tree(&d2));
    assert!(h1.join().unwrap().is_ok());
    assert!(h2.join().unwrap().is_ok());
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn refresh_tree_refuses_without_screen_state() {
    let runner = FakeRunner::new(|_, _| Ok(fixture_bytes("settings.xml")));
    let dev = device(runner);
    let err = refresh_tree(&dev).unwrap_err();
    assert!(err.contains("no screen state"));
}

#[test]
fn tree_fingerprint_changes_with_focus_and_quantisation() {
    let focus = "com.example.app/Main";
    let mut t1 = uitree_helpers::thumb(0x10);
    let mut t2 = uitree_helpers::thumb(0x1f);
    // Same top four bits -> same quantised fingerprint.
    assert_eq!(fingerprint(focus, &t1), fingerprint(focus, &t2));
    t1.px[0] = 0x20;
    t2.px[0] = 0x20;
    assert_eq!(fingerprint(focus, &t1), fingerprint(focus, &t2));
    assert_ne!(
        fingerprint(focus, &t1),
        fingerprint("com.example.other/Main", &t1)
    );
}
