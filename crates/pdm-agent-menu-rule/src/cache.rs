//! The parsed state for the whole process.
//!
//! Explorer makes two handler instances for each menu opening, so the parsed state is kept here
//! and shared. An entry is reused while the file keeps its path, write time and size. A cold
//! cache gives [`Lookup::Pending`] to a caller that may not be slow, so the menu can answer
//! without reading the file on Explorer's own thread.

use crate::{StateRead, read_state};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

struct Entry {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    state: Arc<StateRead>,
}

/// The parsed state for the whole process, by the state file's path, write time and size.
/// Explorer makes two handler instances for each menu opening, so the cache is shared.
pub struct StateCache {
    inner: Mutex<Option<Entry>>,
}

/// What a lookup gives.
#[derive(Debug)]
pub enum Lookup {
    Ready(Arc<StateRead>),
    /// The cache is cold and the caller may not be slow: the DLL returns E_PENDING.
    Pending,
}

impl StateCache {
    /// An empty cache. `const`, so the DLL can keep one in a `static`.
    pub const fn new() -> StateCache {
        StateCache { inner: Mutex::new(None) }
    }

    /// The state of the file at `path`.
    ///
    /// A file that cannot be read gives an unknown state, which is not cached. A changed file
    /// gives [`Lookup::Pending`] when `ok_to_be_slow` is false. Else it is read and cached.
    pub fn get(&self, path: &Path, ok_to_be_slow: bool) -> Lookup {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) => return Lookup::Ready(Arc::new(StateRead::Unknown(format!("{}: {e}", path.display())))),
        };
        let modified = meta.modified().ok();
        let len = meta.len();
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.as_ref().filter(|e| e.path == path && e.modified == modified && e.len == len) {
            return Lookup::Ready(Arc::clone(&entry.state));
        }
        if !ok_to_be_slow {
            return Lookup::Pending;
        }
        let state = Arc::new(read_state(path));
        *guard = Some(Entry { path: path.to_path_buf(), modified, len, state: Arc::clone(&state) });
        Lookup::Ready(state)
    }
}

impl Default for StateCache {
    fn default() -> Self {
        StateCache::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pdm_agent_core::paths::ProjectPath;
    use pdm_agent_core::store::{LocalFile, STATE_FORMAT, State};

    fn local(path: &str) -> LocalFile {
        LocalFile {
            path: ProjectPath::new(path).unwrap(),
            item: format!("it-{path}"),
            version: "v-1".into(),
            number: 1,
            sha256: "0".repeat(64),
            checked_out: false,
            design: Default::default(),
            properties: Default::default(),
        }
    }

    fn save(root: &Path, files: &[&str]) {
        let mut state = State { format: STATE_FORMAT, files: Default::default(), account: None };
        for f in files {
            state.put(local(f));
        }
        state.save(root).unwrap();
    }

    fn known_files(lookup: &Lookup) -> Option<usize> {
        match lookup {
            Lookup::Ready(s) => match s.as_ref() {
                StateRead::Known(state) => Some(state.files.len()),
                StateRead::Unknown(_) => None,
            },
            Lookup::Pending => None,
        }
    }

    #[test]
    fn a_cold_cache_is_pending_when_the_caller_may_not_be_slow() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &["Folder/Bracket.sc"]);
        let cache = StateCache::new();
        assert!(matches!(cache.get(&State::file_path(dir.path()), false), Lookup::Pending));
    }

    #[test]
    fn a_slow_caller_reads_once_and_then_the_cache_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = State::file_path(dir.path());
        save(dir.path(), &["Folder/Bracket.sc"]);
        let cache = StateCache::new();
        assert_eq!(known_files(&cache.get(&path, true)), Some(1));
        assert_eq!(known_files(&cache.get(&path, false)), Some(1));
    }

    #[test]
    fn a_changed_size_is_pending_when_not_slow_and_read_when_slow() {
        let dir = tempfile::tempdir().unwrap();
        let path = State::file_path(dir.path());
        save(dir.path(), &["Folder/Bracket.sc"]);
        let cache = StateCache::new();
        assert_eq!(known_files(&cache.get(&path, true)), Some(1));
        save(dir.path(), &["Folder/Bracket.sc", "Folder/Other.sc"]);
        assert!(matches!(cache.get(&path, false), Lookup::Pending));
        assert_eq!(known_files(&cache.get(&path, true)), Some(2));
    }

    #[test]
    fn a_missing_file_is_unknown_and_not_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("state.json");
        let cache = StateCache::new();
        match cache.get(&path, false) {
            Lookup::Ready(s) => assert!(matches!(s.as_ref(), StateRead::Unknown(_))),
            Lookup::Pending => panic!("a missing file gives Ready(Unknown)"),
        }
    }
}
