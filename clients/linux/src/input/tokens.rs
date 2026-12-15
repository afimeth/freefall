//! The RemoteDesktop restore token, in
//! `$XDG_STATE_HOME/freefall/portal-remote-desktop.json`.
//!
//! Same rules as the capture package's store: directory 0700, file 0600, a
//! file that group or others can access is refused, and every write replaces
//! the file atomically (temp file, then rename). A token is single-use: each
//! `Start` returns the next one.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const FILE: &str = "portal-remote-desktop.json";
const KEY: &str = "remote-desktop";

pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new(dir: &Path) -> Self {
        TokenStore { path: dir.join(FILE) }
    }

    pub fn load(&self) -> Result<Option<String>, String> {
        let meta = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("token store: {e}")),
        };
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("token store: {} is readable by others; refusing it (chmod 600)", self.path.display()));
        }
        let text = fs::read_to_string(&self.path).map_err(|e| format!("token store: {e}"))?;
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("token store: {e}"))?;
        Ok(v.get(KEY).and_then(|t| t.as_str()).filter(|t| !t.is_empty()).map(str::to_owned))
    }

    pub fn save(&self, token: Option<&str>) -> Result<(), String> {
        let dir = self.path.parent().ok_or("token store: no directory")?;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("token store: {e}"))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("token store: {e}"))?;
        let body = match token {
            Some(t) => serde_json::json!({ KEY: t }),
            None => serde_json::json!({}),
        };
        let tmp = self.path.with_extension(format!("json.tmp{}", std::process::id()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("token store: {e}"))?;
        f.write_all(body.to_string().as_bytes()).and_then(|_| f.sync_all()).map_err(|e| format!("token store: {e}"))?;
        fs::rename(&tmp, &self.path).map_err(|e| format!("token store: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_replace_and_refuse_open_files() {
        let dir = std::env::temp_dir().join(format!("ff-input-tokens-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = TokenStore::new(&dir.join("freefall"));
        assert_eq!(store.load().unwrap(), None);
        store.save(Some("one")).unwrap();
        assert_eq!(store.load().unwrap().as_deref(), Some("one"));
        store.save(Some("two")).unwrap();
        assert_eq!(store.load().unwrap().as_deref(), Some("two"));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join("freefall")), 0o700);
        assert_eq!(mode(&dir.join("freefall").join(FILE)), 0o600);
        store.save(None).unwrap();
        assert_eq!(store.load().unwrap(), None);
        fs::set_permissions(dir.join("freefall").join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.load().is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
