mod uitree_helpers;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use freefall_android::uitree::{DUMP_TIMEOUT, dump_tree};
use uitree_helpers::{
    FakeRunner, SERIAL, device, device_with_runner, fixture_bytes, xml_with_trailer,
};

#[test]
fn dump_uses_exec_out_command_and_twenty_second_timeout() {
    let runner = FakeRunner::new(|_, _| Ok(xml_with_trailer("settings.xml")));
    let dev = device(runner.clone());
    let roots = dump_tree(&dev).unwrap();
    assert_eq!(roots.len(), 1);
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    let (args, timeout) = &calls[0];
    let joined = args.join(" ");
    assert!(joined.contains("exec-out"), "args: {joined}");
    assert!(
        joined.contains("uiautomator dump /dev/tty"),
        "args: {joined}"
    );
    assert_eq!(*timeout, DUMP_TIMEOUT);
    assert_eq!(DUMP_TIMEOUT, Duration::from_secs(20));
}

#[test]
fn dump_retries_once_on_idle_state_error_in_stderr() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let runner = FakeRunner::new(move |_, _| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Err("ERROR: could not get idle state".into())
        } else {
            Ok(xml_with_trailer("settings.xml"))
        }
    });
    let dev = device(runner.clone());
    let roots = dump_tree(&dev).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(runner.call_count(), 2);
}

#[test]
fn dump_retries_once_on_idle_state_error_in_stdout() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let runner = FakeRunner::new(move |_, _| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(b"ERROR: could not get idle state\n".to_vec())
        } else {
            Ok(fixture_bytes("settings.xml"))
        }
    });
    let dev = device(runner.clone());
    assert_eq!(dump_tree(&dev).unwrap().len(), 1);
    assert_eq!(runner.call_count(), 2);
}

#[test]
fn dump_gives_up_after_one_idle_retry() {
    let runner = FakeRunner::new(|_, _| Err("ERROR: could not get idle state".into()));
    let dev = device(runner.clone());
    let err = dump_tree(&dev).unwrap_err();
    assert!(err.contains("could not get idle state"));
    assert_eq!(runner.call_count(), 2);
}

#[test]
fn dump_does_not_retry_other_errors() {
    let runner = FakeRunner::new(|_, _| Err("adb offline".into()));
    let dev = device(runner.clone());
    let err = dump_tree(&dev).unwrap_err();
    assert!(err.contains("adb offline"), "{err}");
    assert!(err.starts_with(freefall_android::adb::ADB_OFFLINE), "{err}");
    assert_eq!(runner.call_count(), 1);
}

#[test]
fn dump_is_serialised_per_device_serial() {
    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let (cur, max) = (current.clone(), max_seen.clone());
    let runner = FakeRunner::new(move |_, _| {
        let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
        max.fetch_max(now, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        cur.fetch_sub(1, Ordering::SeqCst);
        Ok(fixture_bytes("settings.xml"))
    });
    let dev = device_with_runner(runner.clone(), SERIAL);
    let mut handles = Vec::new();
    for _ in 0..2 {
        let dev = dev.clone();
        handles.push(thread::spawn(move || dump_tree(&dev).unwrap()));
    }
    for handle in handles {
        assert_eq!(handle.join().unwrap().len(), 1);
    }
    assert_eq!(max_seen.load(Ordering::SeqCst), 1);
    assert_eq!(runner.call_count(), 2);
}

#[test]
fn different_devices_hold_separate_mutexes() {
    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let (cur, max) = (current.clone(), max_seen.clone());
    let runner = FakeRunner::new(move |_, _| {
        let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
        max.fetch_max(now, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(80));
        cur.fetch_sub(1, Ordering::SeqCst);
        Ok(fixture_bytes("settings.xml"))
    });
    let a = device_with_runner(runner.clone(), "serial-a");
    let b = device_with_runner(runner.clone(), "serial-b");
    let ha = thread::spawn(move || dump_tree(&a).unwrap());
    let hb = thread::spawn(move || dump_tree(&b).unwrap());
    ha.join().unwrap();
    hb.join().unwrap();
    assert_eq!(max_seen.load(Ordering::SeqCst), 2);
}

#[test]
fn concurrent_calls_on_the_same_serial_share_a_lock_across_devices() {
    // Two Device values with the same serial still serialise their dumps.
    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let (cur, max) = (current.clone(), max_seen.clone());
    let runner = FakeRunner::new(move |_, _| {
        let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
        max.fetch_max(now, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(50));
        cur.fetch_sub(1, Ordering::SeqCst);
        Ok(fixture_bytes("settings.xml"))
    });
    let a = device_with_runner(runner.clone(), "shared-serial");
    let b = device_with_runner(runner.clone(), "shared-serial");
    let ha = thread::spawn(move || dump_tree(&a).unwrap());
    let hb = thread::spawn(move || dump_tree(&b).unwrap());
    ha.join().unwrap();
    hb.join().unwrap();
    assert_eq!(max_seen.load(Ordering::SeqCst), 1);
}

#[test]
fn dump_serialises_against_a_blocked_call() {
    let in_call = Arc::new(Mutex::new(false));
    let overlap = Arc::new(Mutex::new(false));
    let (in_call_c, overlap_c) = (in_call.clone(), overlap.clone());
    let runner = FakeRunner::new(move |_, _| {
        let mut busy = in_call_c.lock().unwrap();
        if *busy {
            *overlap_c.lock().unwrap() = true;
        }
        *busy = true;
        drop(busy);
        thread::sleep(Duration::from_millis(40));
        *in_call_c.lock().unwrap() = false;
        Ok(fixture_bytes("settings.xml"))
    });
    let dev = device(runner);
    let a = dev.clone();
    let t = thread::spawn(move || dump_tree(&a).unwrap());
    dump_tree(&dev).unwrap();
    t.join().unwrap();
    assert!(!*overlap.lock().unwrap());
}
