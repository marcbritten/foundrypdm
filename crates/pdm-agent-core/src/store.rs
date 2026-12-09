//! The agent's record of each local copy: which item and version it is, the content that
//! version has, and whether this user has it checked out.
//!
//! Kept in `<local root>/.pdm-agent/state.json`, written crash-safely after each change. The
//! folder starts with a dot, so the folder watcher ignores it.

use crate::fsutil::write_atomic;
use crate::paths::ProjectPath;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STATE_DIR: &str = ".pdm-agent";
const STATE_FILE: &str = "state.json";
/// The format of `state.json`; a newer one is refused, never overwritten. 2: each file's design
/// stamp.
pub const STATE_FORMAT: u32 = 2;

/// What the agent knows of the design stamp ([`crate::stamp`]) in the version a local copy is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignRecord {
    /// Never read (recorded before stamps, a type no connector stamps, or no stamp key set), or
    /// it didn't read.
    #[default]
    Unknown,
    /// Read, and there is none (added before stamps).
    Unstamped,
    /// Read: this design id.
    Stamped(String),
}

impl From<crate::stamp::StampRead> for DesignRecord {
    fn from(r: crate::stamp::StampRead) -> Self {
        match r {
            crate::stamp::StampRead::Stamped(id) => DesignRecord::Stamped(id),
            crate::stamp::StampRead::NotStamped => DesignRecord::Unstamped,
            crate::stamp::StampRead::Unreadable(_) => DesignRecord::Unknown,
        }
    }
}

/// One local copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalFile {
    pub path: ProjectPath,
    pub item: String,
    /// The version the local copy started from.
    pub version: String,
    pub number: u32,
    /// That version's content; the local file is unchanged while its hash is this.
    pub sha256: String,
    /// This user holds the lease, so the file is writable.
    pub checked_out: bool,
    /// The design stamp in that version.
    #[serde(default)]
    pub design: DesignRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub format: u32,
    /// By [`ProjectPath::key`].
    pub files: BTreeMap<String, LocalFile>,
    /// The account (holder user) these records belong to: their check-outs are its leases.
    /// Unset in states written before M5.
    #[serde(default)]
    pub account: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        State { format: STATE_FORMAT, files: BTreeMap::new(), account: None }
    }
}

impl State {
    pub fn file_path(root: &Path) -> PathBuf {
        root.join(STATE_DIR).join(STATE_FILE)
    }

    /// The state kept under `root`, or an empty one when there is none yet.
    pub fn load(root: &Path) -> std::io::Result<State> {
        let path = State::file_path(root);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e),
        };
        let state: State = serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::other(format!("{} doesn't read: {e}", path.display())))?;
        if state.format > STATE_FORMAT {
            return Err(std::io::Error::other(format!(
                "{} was written by a newer agent (format {}); this one reads format {STATE_FORMAT}",
                path.display(),
                state.format
            )));
        }
        Ok(state)
    }

    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        let path = State::file_path(root);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Written in this agent's format, whatever format it was read in.
        let mut this = self.clone();
        this.format = STATE_FORMAT;
        let json = serde_json::to_vec_pretty(&this).map_err(std::io::Error::other)?;
        write_atomic(&path, &json)
    }

    pub fn get(&self, path: &ProjectPath) -> Option<&LocalFile> {
        self.files.get(&path.key())
    }

    pub fn put(&mut self, file: LocalFile) {
        self.files.insert(file.path.key(), file);
    }

    pub fn remove(&mut self, path: &ProjectPath) -> Option<LocalFile> {
        self.files.remove(&path.key())
    }

    /// The local copy of an item, if there is one.
    pub fn by_item(&self, item: &str) -> Option<&LocalFile> {
        self.files.values().find(|f| f.item == item)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn file(path: &str) -> LocalFile {
        LocalFile {
            path: ProjectPath::new(path).unwrap(),
            item: "i1".into(),
            version: "v1".into(),
            number: 1,
            sha256: "ab".into(),
            checked_out: false,
            design: DesignRecord::Unknown,
        }
    }

    #[test]
    fn saves_and_loads_by_key() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(State::load(dir.path()).unwrap(), State::default());
        let mut s = State::default();
        s.put(file("Project A/Bracket.sc"));
        s.save(dir.path()).unwrap();
        let back = State::load(dir.path()).unwrap();
        assert_eq!(back, s);
        let spelled = ProjectPath::new(if cfg!(windows) { "project a/BRACKET.sc" } else { "Project A/Bracket.sc" }).unwrap();
        assert!(back.get(&spelled).is_some());
        assert_eq!(back.by_item("i1").map(|f| f.number), Some(1));
    }

    #[test]
    fn a_newer_format_is_refused_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(STATE_DIR)).unwrap();
        std::fs::write(State::file_path(dir.path()), br#"{"format": 99, "files": {}}"#).unwrap();
        let e = State::load(dir.path()).unwrap_err().to_string();
        assert!(e.contains("newer agent"), "{e}");
    }
}
