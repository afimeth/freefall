//! ScreenCast restore tokens, so the portal asks once per machine.
//!
//! `<dir>/portal-screencast.json`, directory 0700, file 0600. The store
//! refuses a file that group or others may read or write: a restore token
//! lets anyone on the session bus capture the screen without asking.
//! Keys: `"monitor"` or `"window:<desktopFile or resourceClass>"`.
//! Tokens are single-use: `take` removes one, the portal's `Start` returns a
//! new one, and `put` stores it. Every change replaces the file atomically
//! (write a temp file, fsync, rename).

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "portal-screencast.json";

#[derive(Debug)]
pub struct TokenStore {
    path: PathBuf,
    tokens: BTreeMap<String, String>,
}

/// `$XDG_STATE_HOME/freefall`, default `~/.local/state/freefall`.
pub fn default_dir() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/nonexistent"));
    state.join("freefall")
}

impl TokenStore {
    /// Open (and create if needed) the store in `dir`. Fails if the existing
    /// file is readable or writable by group or others, or is not a plain file.
    pub fn load(dir: &Path) -> Result<TokenStore, String> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("capture tokens: cannot create {}: {e}", dir.display()))?;
        // Our own directory: tighten it if it was created looser.
        let dmeta = fs::symlink_metadata(dir).map_err(|e| format!("capture tokens: {}: {e}", dir.display()))?;
        if !dmeta.is_dir() {
            return Err(format!("capture tokens: {} is not a directory", dir.display()));
        }
        if dmeta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("capture tokens: chmod 0700 {}: {e}", dir.display()))?;
        }
        let path = dir.join(FILE_NAME);
        let tokens = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("capture tokens: {}: {e}", path.display())),
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(format!("capture tokens: {} is not a plain file", path.display()));
                }
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(format!(
                        "capture tokens: {} has mode {mode:o}; it must be 0600 (chmod 600 it or delete it)",
                        path.display()
                    ));
                }
                let text = fs::read_to_string(&path).map_err(|e| format!("capture tokens: {}: {e}", path.display()))?;
                parse(&text).ok_or_else(|| format!("capture tokens: {} is not a token file", path.display()))?
            }
        };
        Ok(TokenStore { path, tokens })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored token for `key`, if any, without using it up.
    pub fn peek(&self, key: &str) -> Option<&str> {
        self.tokens.get(key).map(String::as_str)
    }

    /// Remove and return the token for `key`. The removal is saved at once:
    /// a token is single-use, the portal replaces it on every Start.
    pub fn take(&mut self, key: &str) -> Result<Option<String>, String> {
        let t = self.tokens.remove(key);
        if t.is_some() {
            self.save()?;
        }
        Ok(t)
    }

    /// Store the new token for `key`, replacing the file atomically.
    pub fn put(&mut self, key: &str, token: &str) -> Result<(), String> {
        self.tokens.insert(key.to_string(), token.to_string());
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let dir = self.path.parent().ok_or("capture tokens: no directory")?;
        let tmp = dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let body = serde_json::json!({ "v": 1, "tokens": self.tokens }).to_string();
        let res = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &self.path)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(format!("capture tokens: cannot write {}: {e}", self.path.display()));
        }
        Ok(())
    }
}

fn parse(text: &str) -> Option<BTreeMap<String, String>> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("v")?.as_u64()? != 1 {
        return None;
    }
    let mut out = BTreeMap::new();
    for (k, t) in v.get("tokens")?.as_object()? {
        out.insert(k.clone(), t.as_str()?.to_string());
    }
    Some(out)
}
