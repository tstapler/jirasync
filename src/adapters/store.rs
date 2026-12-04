//! Filesystem adapter: the mirror directory plus per-issue base snapshots in the
//! XDG state dir (never inside the repo tree).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::error::SyncError;
use crate::domain::fields::is_valid_key;
use crate::domain::index::IndexRow;

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    let io = |source| SyncError::Io { path: path.to_path_buf(), source };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, bytes).map_err(io)?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io(e)
    })
}

pub fn default_state_root() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join("jirasync");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/state/jirasync")
}

/// Canonicalize the deepest existing ancestor and re-append the rest, so the state key is the
/// same before and after the mirror directory is first created (symlinked or relative paths).
fn canonical_even_if_missing(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().map_or_else(|_| p.to_path_buf(), |c| c.join(p)) };
    let mut tail = vec![];
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            return tail.iter().rev().fold(c, |acc, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

pub struct Store {
    mirror: PathBuf,
    state: PathBuf,
}

impl Store {
    /// `state_root/<hash of output dir>` keeps projects with different mirrors apart.
    pub fn new(output_dir: &Path, state_root: &Path) -> Self {
        let abs = canonical_even_if_missing(output_dir);
        let h = Sha256::digest(abs.to_string_lossy().as_bytes());
        let id: String = h.iter().take(6).map(|b| format!("{b:02x}")).collect();
        Self { mirror: output_dir.to_path_buf(), state: state_root.join(id) }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state
    }
    pub fn issues_dir(&self) -> PathBuf {
        self.mirror.join("issues")
    }
    pub fn index_path(&self) -> PathBuf {
        self.mirror.join("index.jsonl")
    }

    fn checked(key: &str) -> Result<(), SyncError> {
        if is_valid_key(key) { Ok(()) } else { Err(SyncError::InvalidKey(key.to_string())) }
    }
    pub fn issue_path(&self, key: &str) -> Result<PathBuf, SyncError> {
        Self::checked(key)?;
        Ok(self.issues_dir().join(format!("{key}.json")))
    }
    pub fn conflict_path(&self, key: &str) -> Result<PathBuf, SyncError> {
        Self::checked(key)?;
        Ok(self.issues_dir().join(format!("{key}.conflict.json")))
    }
    fn base_path(&self, key: &str) -> Result<PathBuf, SyncError> {
        Self::checked(key)?;
        Ok(self.state.join("base").join(format!("{key}.json")))
    }

    pub fn read_json(path: &Path) -> Result<Option<Value>, SyncError> {
        match fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|source| SyncError::Json { path: path.to_path_buf(), source }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(SyncError::Io { path: path.to_path_buf(), source }),
        }
    }
    pub fn write_json(path: &Path, v: &Value) -> Result<(), SyncError> {
        let mut s = serde_json::to_string_pretty(v).expect("Value serializes");
        s.push('\n');
        write_atomic(path, s.as_bytes())
    }

    pub fn read_local(&self, key: &str) -> Result<Option<Value>, SyncError> {
        Self::read_json(&self.issue_path(key)?)
    }
    pub fn read_base(&self, key: &str) -> Result<Option<Value>, SyncError> {
        Self::read_json(&self.base_path(key)?)
    }
    pub fn write_local(&self, key: &str, v: &Value) -> Result<(), SyncError> {
        Self::write_json(&self.issue_path(key)?, v)
    }
    pub fn write_base(&self, key: &str, v: &Value) -> Result<(), SyncError> {
        Self::write_json(&self.base_path(key)?, v)
    }
    pub fn write_conflict(&self, key: &str, v: &Value) -> Result<(), SyncError> {
        Self::write_json(&self.conflict_path(key)?, v)
    }
    pub fn remove_conflict(&self, key: &str) -> Result<(), SyncError> {
        let p = self.conflict_path(key)?;
        match fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(SyncError::Io { path: p, source }),
        }
    }

    fn list_json(&self) -> Result<Vec<(String, PathBuf)>, SyncError> {
        let dir = self.issues_dir();
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(source) => return Err(SyncError::Io { path: dir, source }),
        };
        let mut out = vec![];
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".json")
                && !stem.ends_with(".conflict") {
                    out.push((stem.to_string(), e.path()));
                }
        }
        out.sort();
        Ok(out)
    }

    /// Mirrored issues (files named by a valid key).
    pub fn local_keys(&self) -> Result<Vec<String>, SyncError> {
        Ok(self.list_json()?.into_iter().map(|(k, _)| k).filter(|k| is_valid_key(k)).collect())
    }
    /// Files in `issues/` whose name is not a key: candidates for `create`.
    pub fn new_files(&self) -> Result<Vec<PathBuf>, SyncError> {
        Ok(self.list_json()?.into_iter().filter(|(k, _)| !is_valid_key(k)).map(|(_, p)| p).collect())
    }

    pub fn last_pull(&self, name: &str) -> Option<DateTime<Utc>> {
        let s = fs::read_to_string(self.state.join("last_pull").join(name)).ok()?;
        DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.with_timezone(&Utc))
    }
    pub fn set_last_pull(&self, name: &str, t: DateTime<Utc>) -> Result<(), SyncError> {
        write_atomic(&self.state.join("last_pull").join(name), t.to_rfc3339().as_bytes())
    }

    pub fn write_index(&self, rows: &[IndexRow]) -> Result<(), SyncError> {
        let mut s = String::new();
        for r in rows {
            s.push_str(&serde_json::to_string(r).expect("row serializes"));
            s.push('\n');
        }
        write_atomic(&self.index_path(), s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn state_dir_should_not_change_When_the_mirror_dir_is_created_later() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let out = root.path().join("nested/jira");
        let before = Store::new(&out, state.path()).state_dir().to_path_buf();
        std::fs::create_dir_all(&out).unwrap();
        assert_eq!(Store::new(&out, state.path()).state_dir(), before);
        // A `..` detour through a real directory resolves to the same key.
        let detour = root.path().join("nested/../nested/jira");
        assert_eq!(Store::new(&detour, state.path()).state_dir(), before);
    }

    #[test]
    fn write_atomic_should_leave_no_tmp_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b.json");
        write_atomic(&p, b"{}").unwrap();
        write_atomic(&p, b"{\"x\":1}").unwrap();
        let names: Vec<_> = fs::read_dir(p.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1);
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"x\":1}");
    }

    #[test]
    fn store_should_keep_base_outside_mirror_and_reject_bad_keys() {
        let out = tempfile::tempdir().unwrap();
        let st = tempfile::tempdir().unwrap();
        let s = Store::new(out.path(), st.path());
        s.write_base("A-1", &json!({"key":"A-1"})).unwrap();
        assert!(s.state_dir().starts_with(st.path()));
        assert_eq!(s.read_base("A-1").unwrap().unwrap()["key"], "A-1");
        assert!(!out.path().join("issues").exists());
        assert!(matches!(s.write_local("../x", &json!({})), Err(SyncError::InvalidKey(_))));
    }
}
