//! Keeps the status's view of open documents current while a program has a file of the local
//! root open. It asks only then, on the connector's one connection, and reads again after each
//! of the program's events (or every few seconds when the connector cannot follow).

use crate::activity::{Activity, ProgramRead};
use pdm_agent_core::connector::{Operation, extension_of};
use pdm_agent_core::registry::Registry;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Read again at least this often, also when no event came.
const FALLBACK: Duration = Duration::from_secs(10);
/// Read again this often when the connector cannot follow its program.
const POLL: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Monitor {
    last_read: HashMap<String, Instant>,
}

impl Monitor {
    /// One step, after each job and each wake of the worker. `true` when it changed what the
    /// status shows (publish then).
    pub fn step(&mut self, activity: &mut Activity, registry: &mut Registry) -> bool {
        if !activity.any_open() {
            for c in registry.iter_mut().filter(|c| c.lock_convention().is_some()) {
                c.disconnect();
            }
            self.last_read.clear();
            return activity.clear_program_reads();
        }
        let files = activity.open_files();
        let mut read_any = false;
        for c in registry.iter_mut() {
            if c.lock_convention().is_none() {
                continue;
            }
            let extensions = c.info().extensions.clone();
            if !files.iter().any(|f| extension_of(f).is_some_and(|e| extensions.contains(&e))) {
                continue;
            }
            let id = c.info().id.clone();
            let changed = c.documents_changed();
            let due = changed == Some(true)
                || match self.last_read.get(&id) {
                    None => true,
                    Some(at) => at.elapsed() >= FALLBACK || (changed.is_none() && at.elapsed() >= POLL),
                };
            if !due {
                continue;
            }
            let documents = if c.operations().contains(&Operation::OpenDocuments) {
                c.open_documents().map_err(|e| format!("{id}: {e}"))
            } else {
                Err(format!("{id} can't list its open documents now"))
            };
            let reachable_pid = c.reachable_pid();
            activity.set_program_read(ProgramRead { connector: id.clone(), extensions, documents, reachable_pid });
            self.last_read.insert(id, Instant::now());
            read_any = true;
        }
        read_any
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, OpenDocument};
    use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
    use pdm_agent_core::store::State;
    use pdm_agent_core::watch::FolderEvent;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A lock file is the document's path with `.lock` added (a file that exists is a live lock).
    struct Locks;

    impl LockConvention for Locks {
        fn lock_for(&self, document: &Path) -> PathBuf {
            let mut name = document.as_os_str().to_os_string();
            name.push(".lock");
            PathBuf::from(name)
        }
        fn document_for(&self, lock_file: &Path) -> Option<PathBuf> {
            lock_file.to_str()?.strip_suffix(".lock").map(PathBuf::from)
        }
        fn read(&self, lock_file: &Path) -> LockState {
            if lock_file.exists() { LockState::Unreadable("a test lock".into()) } else { LockState::Absent }
        }
    }

    /// What the fake connector was asked, shared with the test.
    #[derive(Clone, Default)]
    struct Counts {
        reads: Arc<AtomicUsize>,
        disconnects: Arc<AtomicUsize>,
        /// What `documents_changed` answers.
        changed: Arc<Mutex<Option<bool>>>,
    }

    impl Counts {
        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
        fn disconnects(&self) -> usize {
            self.disconnects.load(Ordering::SeqCst)
        }
    }

    struct Fake {
        info: ConnectorInfo,
        counts: Counts,
    }

    impl Connector for Fake {
        fn info(&self) -> &ConnectorInfo {
            &self.info
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            BTreeSet::from([Operation::OpenDocuments])
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
        fn lock_convention(&self) -> Option<Arc<dyn LockConvention>> {
            Some(Arc::new(Locks))
        }
        fn open_documents(&mut self) -> Result<Vec<OpenDocument>, ConnectorError> {
            self.counts.reads.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn reachable_pid(&mut self) -> Option<u32> {
            Some(10)
        }
        fn documents_changed(&mut self) -> Option<bool> {
            *self.counts.changed.lock().unwrap()
        }
        fn disconnect(&mut self) {
            self.counts.disconnects.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn registry_with(counts: &Counts) -> Registry {
        let info = ConnectorInfo { id: "solidcraft".into(), kind: "solidcraft".into(), extensions: vec!["sc".into()] };
        let fake: Box<dyn Connector> = Box::new(Fake { info, counts: counts.clone() });
        Registry::new(vec![fake])
    }

    #[test]
    fn no_open_file_means_no_read_and_a_disconnect() {
        let counts = Counts::default();
        let mut registry = registry_with(&counts);
        let mut activity = Activity::new(Path::new("C:/PDM"), None);
        let mut monitor = Monitor::default();
        assert!(!monitor.step(&mut activity, &mut registry));
        assert_eq!(counts.reads(), 0);
        assert_eq!(counts.disconnects(), 1);
    }

    #[test]
    fn a_live_lock_reads_and_then_follows_the_connector() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let document = root.join("A").join("Bracket.sc");
        std::fs::create_dir_all(document.parent().unwrap()).unwrap();
        std::fs::write(Locks.lock_for(&document), b"lock").unwrap();
        let mut activity = Activity::new(root, None);
        let lock = LockState::Held(LockInfo {
            user: "designer".into(),
            host: "PC1".into(),
            app: "SolidCraft 0.57.0".into(),
            opened: now_secs(),
            refreshed: now_secs(),
            stale_after: 180,
            pid: Some(10),
        });
        activity.on_events(&State::default(), &[FolderEvent::LockChanged { document, state: lock }], "2026-12-07T10:00:00Z");

        let counts = Counts::default();
        let mut registry = registry_with(&counts);
        let mut monitor = Monitor::default();
        // The first step after the open reads, whatever the connector says about changes.
        assert!(monitor.step(&mut activity, &mut registry));
        assert_eq!(counts.reads(), 1);
        // At once after that, with no change, it does not read again.
        *counts.changed.lock().unwrap() = Some(false);
        assert!(!monitor.step(&mut activity, &mut registry));
        assert_eq!(counts.reads(), 1);
        // A change reads again.
        *counts.changed.lock().unwrap() = Some(true);
        assert!(monitor.step(&mut activity, &mut registry));
        assert_eq!(counts.reads(), 2);
    }

    #[test]
    fn the_last_document_closed_disconnects_and_forgets_the_reads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let document = root.join("A").join("Bracket.sc");
        let mut activity = Activity::new(root, None);
        let lock = LockState::Held(LockInfo {
            user: "designer".into(),
            host: "PC1".into(),
            app: "SolidCraft 0.57.0".into(),
            opened: now_secs(),
            refreshed: now_secs(),
            stale_after: 180,
            pid: Some(10),
        });
        activity.on_events(&State::default(), &[FolderEvent::LockChanged { document: document.clone(), state: lock }], "2026-12-07T10:00:00Z");
        let counts = Counts::default();
        let mut registry = registry_with(&counts);
        let mut monitor = Monitor::default();
        assert!(monitor.step(&mut activity, &mut registry));
        activity.on_events(&State::default(), &[FolderEvent::LockChanged { document, state: LockState::Absent }], "2026-12-07T10:00:01Z");
        assert!(monitor.step(&mut activity, &mut registry));
        assert_eq!(counts.disconnects(), 1);
        assert!(!monitor.step(&mut activity, &mut registry));
    }
}
