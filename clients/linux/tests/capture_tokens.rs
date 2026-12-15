//! Restore-token store: round trip, atomic replace, permission refusal.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use freefall_linux::capture::tokens::{FILE_NAME, TokenStore};

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("freefall-capture-tokens-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

fn mode(p: &std::path::Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn round_trip_and_single_use() {
    let dir = tmpdir("rt").join("freefall");
    let mut s = TokenStore::load(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(s.take("monitor").unwrap(), None);
    s.put("monitor", "tok-1").unwrap();
    s.put("window:org.kde.kate", "tok-w").unwrap();
    assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);

    let mut s2 = TokenStore::load(&dir).unwrap();
    assert_eq!(s2.peek("monitor"), Some("tok-1"));
    assert_eq!(s2.take("monitor").unwrap().as_deref(), Some("tok-1"));
    // Taken means gone, also on disk.
    let mut s3 = TokenStore::load(&dir).unwrap();
    assert_eq!(s3.take("monitor").unwrap(), None);
    assert_eq!(s3.peek("window:org.kde.kate"), Some("tok-w"));
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn replace_is_atomic_and_leaves_no_temp_file() {
    let dir = tmpdir("atomic");
    let mut s = TokenStore::load(&dir).unwrap();
    s.put("monitor", "old").unwrap();
    let ino_before = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(dir.join(FILE_NAME)).unwrap().ino()
    };
    s.put("monitor", "new").unwrap();
    let ino_after = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(dir.join(FILE_NAME)).unwrap().ino()
    };
    assert_ne!(ino_before, ino_after, "a new file was renamed into place, not rewritten in place");
    let names: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(names, vec![FILE_NAME.to_string()]);
    assert_eq!(TokenStore::load(&dir).unwrap().peek("monitor"), Some("new"));
    assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_group_or_other_readable_files() {
    let dir = tmpdir("perm");
    TokenStore::load(&dir).unwrap().put("monitor", "t").unwrap();
    let f = dir.join(FILE_NAME);
    for m in [0o644, 0o640, 0o604, 0o620, 0o602] {
        fs::set_permissions(&f, fs::Permissions::from_mode(m)).unwrap();
        let e = TokenStore::load(&dir).unwrap_err();
        assert!(e.contains("0600"), "{m:o}: {e}");
    }
    fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(TokenStore::load(&dir).is_ok());
    // A loose directory of ours is tightened.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    TokenStore::load(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_symlinks_and_garbage() {
    let dir = tmpdir("odd");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let f = dir.join(FILE_NAME);
    std::os::unix::fs::symlink("/etc/hostname", &f).unwrap();
    assert!(TokenStore::load(&dir).is_err());
    fs::remove_file(&f).unwrap();
    fs::write(&f, "{\"v\":2}").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(TokenStore::load(&dir).is_err());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_failed_start_keeps_or_drops_the_token_by_cause() {
    use freefall_linux::capture::portal::{Source, StartError};
    use freefall_linux::capture::settle_token;
    let dir = tmpdir("settle").join("freefall");
    let mut s = TokenStore::load(&dir).unwrap();

    // The portal was not up yet: the token was never used and goes back.
    let msg = settle_token(&mut s, "monitor", Some("tok-1".into()), Source::Monitors, StartError::Failed("no portal".into()));
    assert_eq!(msg, "no portal");
    assert_eq!(TokenStore::load(&dir).unwrap().peek("monitor"), Some("tok-1"));

    // Rejected (cancelled, or not accepted): it stays gone.
    let mut s = TokenStore::load(&dir).unwrap();
    let t = s.take("monitor").unwrap();
    settle_token(&mut s, "monitor", t, Source::Monitors, StartError::Rejected("cancelled".into()));
    assert_eq!(TokenStore::load(&dir).unwrap().peek("monitor"), None);

    // Start ran, then OpenPipeWireRemote failed: the new monitor token is kept,
    // a window token is not (the pick was never checked).
    let fail = |t: &str| StartError::FailedAfterStart { msg: "pw".into(), new_token: Some(t.into()) };
    settle_token(&mut s, "monitor", Some("old".into()), Source::Monitors, fail("tok-2"));
    settle_token(&mut s, "window:org.kde.kate", Some("old-w".into()), Source::Window, fail("tok-w2"));
    let s = TokenStore::load(&dir).unwrap();
    assert_eq!(s.peek("monitor"), Some("tok-2"));
    assert_eq!(s.peek("window:org.kde.kate"), None);
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}
