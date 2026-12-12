//! A folder watcher that reports finished saves of documents and changes to their lock files,
//! for any program.
//!
//! Programs that save safely write a temp file beside the document and rename it over the
//! document (SolidCraft does; so do many others). So the watcher:
//! - ignores hidden files and folders, `*.tmp` and `*.bak`;
//! - waits until a document has been quiet for a moment, then reports it once, with its SHA-256;
//! - doesn't report a document whose content is the same as last reported (an attribute change,
//!   or a file the agent itself wrote after [`SaveWatcher::prime`]);
//! - reports lock files, by each connector's [`LockConvention`], as changes of the document they
//!   belong to: only real changes (a program rewriting its lock every minute isn't one), and once
//!   more when a lock goes stale because its program is gone;
//! - can report the locks already there when it starts ([`SaveWatcher::scan_locks`]).
//!
//! The watcher can't tell who saved a file. The agent compares hashes with what it knows.

use crate::hash::sha256_file;
use crate::lock::{LockConvention, LockState, now_secs};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// How a path in the watched folder counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    /// A document of a watched type.
    Document,
    /// A lock file, of the convention at this index in [`WatchOptions::locks`].
    Lock(usize),
    /// A sidecar file beside a document ([`WatchOptions::export_for`]).
    Sidecar,
    /// Anything else: temp files, backups, hidden files, other file types.
    Ignored,
}

/// What the watcher watches for.
#[derive(Clone)]
pub struct WatchOptions {
    /// Document extensions, lower case, no dot.
    pub extensions: Vec<String>,
    /// How long a file must be quiet before it is reported.
    pub quiet: Duration,
    /// Lock-file conventions, from the connectors.
    pub locks: Vec<Arc<dyn LockConvention>>,
    /// How often held locks are checked for going stale.
    pub stale_check: Duration,
    /// Under these folders every file counts as a document, whatever its type (CAM job folders,
    /// where a posted program's type depends on the post; the shop folder's machines and posts).
    /// Hidden, temp and backup files are still ignored.
    pub any_type_under: Vec<PathBuf>,
    /// Sidecar file suffixes, lower case (such as ".fusion.json"). A file whose name is a document's name
    /// plus one of them is a sidecar of that document.
    pub sidecar_suffixes: Vec<String>,
}

impl fmt::Debug for WatchOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchOptions")
            .field("extensions", &self.extensions)
            .field("quiet", &self.quiet)
            .field("locks", &self.locks.len())
            .field("stale_check", &self.stale_check)
            .field("any_type_under", &self.any_type_under)
            .field("sidecar_suffixes", &self.sidecar_suffixes)
            .finish()
    }
}

impl WatchOptions {
    pub fn new(extensions: &[&str]) -> WatchOptions {
        WatchOptions {
            extensions: extensions.iter().map(|e| e.to_string()).collect(),
            quiet: Duration::from_millis(750),
            locks: vec![],
            stale_check: Duration::from_secs(5),
            any_type_under: Vec::new(),
            sidecar_suffixes: Vec::new(),
        }
    }

    /// The document that `sidecar` belongs to, when its name is a document's name plus a sidecar suffix.
    pub fn export_for(&self, sidecar: &Path) -> Option<PathBuf> {
        let name = sidecar.file_name()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        for s in &self.sidecar_suffixes {
            if !s.is_empty() && lower.len() > s.len() && lower.ends_with(s.as_str()) {
                let stem = &name[..name.len() - s.len()];
                let ext = Path::new(&stem.to_ascii_lowercase()).extension().and_then(|e| e.to_str()).map(str::to_string);
                if ext.is_some_and(|e| self.extensions.contains(&e)) {
                    return Some(sidecar.with_file_name(stem));
                }
            }
        }
        None
    }

    /// Classify `path`. Lock files are checked first, since many are hidden files.
    pub fn classify(&self, path: &Path) -> PathKind {
        if let Some(i) = self.locks.iter().position(|l| l.document_for(path).is_some()) {
            return PathKind::Lock(i);
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return PathKind::Ignored;
        };
        let lower = name.to_ascii_lowercase();
        if name.starts_with('.') || lower.ends_with(".tmp") || lower.ends_with(".bak") {
            return PathKind::Ignored;
        }
        if self.any_type_under.iter().any(|dir| crate::paths::ProjectPath::from_local(dir, path).is_some()) {
            return PathKind::Document;
        }
        if self.export_for(path).is_some() {
            return PathKind::Sidecar;
        }
        match Path::new(&lower).extension().and_then(|e| e.to_str()) {
            Some(ext) if self.extensions.iter().any(|e| e == ext) => PathKind::Document,
            _ => PathKind::Ignored,
        }
    }
}

/// Paths waiting for a quiet moment.
#[derive(Debug, Default)]
pub struct Debouncer {
    pending: HashMap<PathBuf, Instant>,
}

impl Debouncer {
    /// `path` changed at `now`.
    pub fn touch(&mut self, path: PathBuf, now: Instant) {
        self.pending.insert(path, now);
    }

    /// Paths quiet for at least `quiet` at `now`, in path order. They leave the debouncer.
    pub fn due(&mut self, now: Instant, quiet: Duration) -> Vec<PathBuf> {
        let mut due: Vec<PathBuf> =
            self.pending.iter().filter(|(_, t)| now.saturating_duration_since(**t) >= quiet).map(|(p, _)| p.clone()).collect();
        due.sort();
        for p in &due {
            self.pending.remove(p);
        }
        due
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// What the watcher reports.
#[derive(Clone, Debug, PartialEq)]
pub enum FolderEvent {
    /// A document finished changing and its content differs from the last one reported.
    Saved { path: PathBuf, sha256: String, len: u64 },
    /// A document went away.
    Removed { path: PathBuf },
    /// A document's lock file changed, or its lock went stale. [`LockState::is_open`] decides
    /// whether it is open.
    LockChanged { document: PathBuf, state: LockState },
    /// A sidecar file was written beside `export`. The export itself may be unchanged.
    SidecarChanged { export: PathBuf },
    /// The operating system's watcher or a read failed.
    Error(String),
}

/// Whether two lock states are the same for the user: the same holder and opening, equally
/// stale. A newer `refreshed` time alone is no change.
pub fn same_lock(a: &LockState, b: &LockState, now: u64) -> bool {
    match (a, b) {
        (LockState::Absent, LockState::Absent) | (LockState::Unreadable(_), LockState::Unreadable(_)) => true,
        (LockState::Held(x), LockState::Held(y)) => {
            x.user == y.user && x.host == y.host && x.app == y.app && x.opened == y.opened && x.is_stale(now) == y.is_stale(now)
        }
        _ => false,
    }
}

/// Whether an event means something arrived in the watched folder: a create, or a rename whose
/// new name is in the folder (on Linux, a move in from elsewhere is `Modify(Name(To))`, or
/// `Both` when the move stays in the tree).
fn arrives(kind: &notify::EventKind) -> bool {
    use notify::event::{ModifyKind, RenameMode};
    matches!(
        kind,
        notify::EventKind::Create(_) | notify::EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both | RenameMode::Any))
    )
}

/// Every file under `dir`, hidden folders aside. The watcher classifies them.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            match entry.file_type() {
                Ok(t) if t.is_dir() && !hidden => folders.push(path),
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }
}

/// How many times a document that can't be read yet is tried again before it is an error.
const READ_RETRIES: u32 = 5;

/// What the watcher last reported for a document's lock.
struct LockSeen {
    convention: usize,
    state: LockState,
    /// The lock was stale when last reported, so going stale has been told.
    reported_stale: bool,
}

impl LockSeen {
    fn new(convention: usize, state: LockState, now: u64) -> LockSeen {
        let reported_stale = matches!(&state, LockState::Held(info) if info.is_stale(now));
        LockSeen { convention, state, reported_stale }
    }
}

/// Watches one folder tree. Call [`SaveWatcher::poll`] in a loop.
pub struct SaveWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<notify::Result<notify::Event>>,
    options: WatchOptions,
    documents: Debouncer,
    locks: Debouncer,
    sidecars: Debouncer,
    /// New folders, read in full once they are quiet.
    folders: Debouncer,
    /// The last content reported (or primed) for each document.
    known: HashMap<PathBuf, String>,
    retries: HashMap<PathBuf, u32>,
    locks_seen: HashMap<PathBuf, LockSeen>,
    last_stale_check: Instant,
}

impl SaveWatcher {
    /// Start watching `root` and everything under it.
    pub fn new(root: &Path, options: WatchOptions) -> notify::Result<SaveWatcher> {
        let (tx, rx) = channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(SaveWatcher {
            _watcher: watcher,
            rx,
            options,
            documents: Debouncer::default(),
            locks: Debouncer::default(),
            sidecars: Debouncer::default(),
            folders: Debouncer::default(),
            known: HashMap::new(),
            retries: HashMap::new(),
            locks_seen: HashMap::new(),
            last_stale_check: Instant::now(),
        })
    }

    /// Tell the watcher the content a document has now, so a write with that content (the
    /// agent's own download, an attribute change) isn't reported as a save.
    pub fn prime(&mut self, path: PathBuf, sha256: String) {
        self.known.insert(path, sha256);
    }

    /// Report the lock files already under `root` (programs that had documents open before the
    /// watcher started). Hidden folders, such as the agent's own, are skipped.
    pub fn scan_locks(&mut self, root: &Path) -> Vec<FolderEvent> {
        let mut out = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let hidden = entry.file_name().to_string_lossy().starts_with('.');
                match entry.file_type() {
                    Ok(t) if t.is_dir() && !hidden => folders.push(path),
                    Ok(t) if t.is_file() => {
                        if let PathKind::Lock(i) = self.options.classify(&path) {
                            self.report_lock(i, &path, now_secs(), &mut out);
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// Wait up to `wait` and return what happened. Returns as soon as there is something.
    pub fn poll(&mut self, wait: Duration) -> Vec<FolderEvent> {
        let deadline = Instant::now() + wait;
        let tick = Duration::from_millis(50);
        let mut out = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left.min(tick)) {
                Ok(Ok(event)) => {
                    let now = Instant::now();
                    let arrived = arrives(&event.kind);
                    for path in event.paths {
                        // On Linux a new folder can be filled before the OS watch reaches it, so
                        // no event comes for its files. It is read again once it is quiet.
                        if arrived && path.is_dir() {
                            self.folders.touch(path, now);
                            continue;
                        }
                        match self.options.classify(&path) {
                            PathKind::Document => self.documents.touch(path, now),
                            PathKind::Lock(_) => self.locks.touch(path, now),
                            PathKind::Sidecar => self.sidecars.touch(path, now),
                            PathKind::Ignored => {}
                        }
                    }
                }
                Ok(Err(e)) => out.push(FolderEvent::Error(e.to_string())),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    out.push(FolderEvent::Error("the folder watcher stopped".into()));
                    return out;
                }
            }
            self.flush(Instant::now(), &mut out);
            if self.last_stale_check.elapsed() >= self.options.stale_check {
                self.last_stale_check = Instant::now();
                self.check_stale(&mut out);
            }
            if !out.is_empty() || Instant::now() >= deadline {
                return out;
            }
        }
    }

    fn flush(&mut self, now: Instant, out: &mut Vec<FolderEvent>) {
        let quiet = self.options.quiet;
        for folder in self.folders.due(now, quiet) {
            let mut found = Vec::new();
            files_under(&folder, &mut found);
            for path in found {
                match self.options.classify(&path) {
                    PathKind::Document => self.documents.touch(path, now),
                    PathKind::Lock(_) => self.locks.touch(path, now),
                    PathKind::Sidecar => self.sidecars.touch(path, now),
                    PathKind::Ignored => {}
                }
            }
        }
        for path in self.documents.due(now, quiet) {
            if !path.is_file() {
                self.retries.remove(&path);
                self.known.remove(&path);
                if !path.exists() {
                    out.push(FolderEvent::Removed { path });
                }
                continue;
            }
            match sha256_file(&path) {
                Ok((sha256, len)) => {
                    self.retries.remove(&path);
                    if self.known.get(&path) != Some(&sha256) {
                        self.known.insert(path.clone(), sha256.clone());
                        out.push(FolderEvent::Saved { path, sha256, len });
                    }
                }
                Err(e) => {
                    let tries = self.retries.entry(path.clone()).or_insert(0);
                    *tries += 1;
                    if *tries > READ_RETRIES {
                        self.retries.remove(&path);
                        out.push(FolderEvent::Error(format!("{}: {e}", path.display())));
                    } else {
                        // Something still has it open: try again after another quiet spell.
                        self.documents.touch(path, now);
                    }
                }
            }
        }
        let secs = now_secs();
        for lock_file in self.locks.due(now, quiet) {
            if let PathKind::Lock(i) = self.options.classify(&lock_file) {
                self.report_lock(i, &lock_file, secs, out);
            }
        }
        // A sidecar is never a save: it only tells the agent that its export may now be complete.
        for sidecar in self.sidecars.due(now, quiet) {
            if sidecar.is_file()
                && let Some(export) = self.options.export_for(&sidecar)
            {
                out.push(FolderEvent::SidecarChanged { export });
            }
        }
    }

    /// Read a lock file and report it if it differs from what was last reported.
    fn report_lock(&mut self, convention: usize, lock_file: &Path, now: u64, out: &mut Vec<FolderEvent>) {
        let Some(conv) = self.options.locks.get(convention) else { return };
        let Some(document) = conv.document_for(lock_file) else { return };
        let state = conv.read(lock_file);
        let changed = self.locks_seen.get(&document).is_none_or(|seen| !same_lock(&seen.state, &state, now));
        if changed {
            out.push(FolderEvent::LockChanged { document: document.clone(), state: state.clone() });
        }
        // Keep the newest refresh time either way, so staleness is judged on it.
        self.locks_seen.insert(document, LockSeen::new(convention, state, now));
    }

    /// Report held locks that went stale since they were reported fresh (their program is gone
    /// without removing them). A lock refreshed meanwhile is only noted.
    fn check_stale(&mut self, out: &mut Vec<FolderEvent>) {
        let now = now_secs();
        let due: Vec<(PathBuf, usize)> = self
            .locks_seen
            .iter()
            .filter(|(_, seen)| !seen.reported_stale && matches!(&seen.state, LockState::Held(info) if info.is_stale(now)))
            .map(|(doc, seen)| (doc.clone(), seen.convention))
            .collect();
        for (document, convention) in due {
            let Some(conv) = self.options.locks.get(convention) else { continue };
            let state = conv.read(&conv.lock_for(&document));
            let refreshed = matches!(&state, LockState::Held(info) if !info.is_stale(now));
            if !refreshed {
                out.push(FolderEvent::LockChanged { document: document.clone(), state: state.clone() });
            }
            self.locks_seen.insert(document, LockSeen::new(convention, state, now));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::lock::LockInfo;

    /// Office's convention, as a second example: `~$<name>` beside the document.
    struct TildeDollar;
    impl LockConvention for TildeDollar {
        fn lock_for(&self, d: &Path) -> PathBuf {
            d.with_file_name(format!("~${}", d.file_name().unwrap().to_string_lossy()))
        }
        fn document_for(&self, l: &Path) -> Option<PathBuf> {
            let name = l.file_name()?.to_str()?.strip_prefix("~$")?;
            Some(l.with_file_name(name))
        }
        fn read(&self, _: &Path) -> LockState {
            LockState::Unreadable("binary".into())
        }
    }

    #[test]
    fn classifies_by_extension_and_lock_convention() {
        let mut o = WatchOptions::new(&["sc", "pdf"]);
        o.locks.push(Arc::new(TildeDollar));
        let k = |name: &str| o.classify(Path::new(name));
        assert_eq!(k("C:/w/Bracket.sc"), PathKind::Document);
        assert_eq!(k("C:/w/Drawing.PDF"), PathKind::Document);
        assert_eq!(k("C:/w/~$Quote.docx"), PathKind::Lock(0));
        assert_eq!(k("C:/w/.Bracket.sc.save.4242.123456.tmp"), PathKind::Ignored);
        assert_eq!(k("C:/w/Bracket.sc.bak"), PathKind::Ignored);
        assert_eq!(k("C:/w/Bracket.step"), PathKind::Ignored);
        assert_eq!(k("C:/w/.hidden.sc"), PathKind::Ignored);

        // Under a CAM jobs folder any type counts, still not temp, backup or hidden files.
        o.any_type_under = vec![PathBuf::from("C:/w/CAM"), PathBuf::from("C:/w/Shop")];
        assert_eq!(o.classify(Path::new("C:/w/Shop/router.cps")), PathKind::Document);
        let k = |name: &str| o.classify(Path::new(name));
        assert_eq!(k("C:/w/CAM/Plate/Plate.sbp"), PathKind::Document);
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(k("c:/W/cam/Plate/Plate.NC"), PathKind::Document);
        }
        assert_eq!(k("C:/w/CAM/Plate/.Plate.camproj.tmp"), PathKind::Ignored);
        assert_eq!(k("C:/w/CAM/Plate/Plate.camproj.bak"), PathKind::Ignored);
        assert_eq!(k("C:/w/Plate.sbp"), PathKind::Ignored);
        assert_eq!(k("C:/w/CAM"), PathKind::Ignored);
    }

    #[test]
    fn an_export_addins_temp_and_sidecar_files_are_not_documents() {
        let o = WatchOptions::new(&["step", "stp"]);
        assert_eq!(o.classify(Path::new("C:/PDM/.Desk.pdmtmp-4242-ab12cd34.step")), PathKind::Ignored);
        assert_eq!(o.classify(Path::new("C:/PDM/.Desk.step.fusion.pdmtmp-4242-ab12cd34.json")), PathKind::Ignored);
        assert_eq!(o.classify(Path::new("C:/PDM/Desk.step.fusion.json")), PathKind::Ignored);
        assert_eq!(o.classify(Path::new("C:/PDM/Desk.STEP")), PathKind::Document);
    }

    #[test]
    fn a_sidecar_is_classified_by_its_suffix() {
        let o = WatchOptions { sidecar_suffixes: vec![".fusion.json".into()], ..WatchOptions::new(&["step", "stp"]) };
        let sidecar = Path::new("C:/PDM/Desk.step.fusion.json");
        assert_eq!(o.classify(sidecar), PathKind::Sidecar);
        assert_eq!(o.export_for(sidecar), Some(PathBuf::from("C:/PDM/Desk.step")));
        let upper = Path::new("C:/PDM/Desk.STEP.Fusion.JSON");
        assert_eq!(o.classify(upper), PathKind::Sidecar);
        assert_eq!(o.export_for(upper), Some(PathBuf::from("C:/PDM/Desk.STEP")));
        assert_eq!(o.classify(Path::new("C:/PDM/Desk.fusion.json")), PathKind::Ignored);
        assert_eq!(o.classify(Path::new("C:/PDM/.Desk.step.fusion.pdmtmp-4242-ab12cd34.json")), PathKind::Ignored);
        assert_eq!(o.classify(Path::new("C:/PDM/Desk.step")), PathKind::Document);
        assert_eq!(o.export_for(Path::new("C:/PDM/Desk.step")), None);
    }

    #[test]
    fn debouncer_waits_for_quiet() {
        let mut d = Debouncer::default();
        let t0 = Instant::now();
        let q = Duration::from_millis(100);
        d.touch("b.sc".into(), t0);
        d.touch("a.sc".into(), t0 + Duration::from_millis(50));
        assert!(d.due(t0 + Duration::from_millis(99), q).is_empty());
        assert_eq!(d.due(t0 + Duration::from_millis(100), q), vec![PathBuf::from("b.sc")]);
        d.touch("a.sc".into(), t0 + Duration::from_millis(140));
        assert!(d.due(t0 + Duration::from_millis(200), q).is_empty());
        assert_eq!(d.due(t0 + Duration::from_millis(240), q), vec![PathBuf::from("a.sc")]);
        assert!(d.is_empty());
    }

    #[test]
    fn a_refresh_is_not_a_change_but_going_stale_is() {
        let held = |refreshed| {
            LockState::Held(LockInfo { user: "u".into(), host: "h".into(), app: "a".into(), opened: 100, refreshed, stale_after: 180, pid: None })
        };
        assert!(same_lock(&held(100), &held(160), 200));
        assert!(!same_lock(&held(100), &held(300), 300), "one is stale at 300, the other isn't");
        assert!(!same_lock(&held(100), &LockState::Absent, 100));
        assert!(same_lock(&LockState::Unreadable("a".into()), &LockState::Unreadable("b".into()), 0));
    }

    #[test]
    fn a_move_in_counts_as_an_arrival() {
        use notify::event::{CreateKind, DataChange, ModifyKind, RenameMode};
        use notify::EventKind;
        assert!(arrives(&EventKind::Create(CreateKind::Folder)));
        assert!(arrives(&EventKind::Modify(ModifyKind::Name(RenameMode::To))));
        assert!(arrives(&EventKind::Modify(ModifyKind::Name(RenameMode::Both))));
        assert!(!arrives(&EventKind::Modify(ModifyKind::Name(RenameMode::From))), "a move out is not an arrival");
        assert!(!arrives(&EventKind::Modify(ModifyKind::Data(DataChange::Content))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_moved_into_the_root_is_rescanned() {
        let outside = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let folder = outside.path().join("Plate");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("Plate.sc"), "model").unwrap();
        let mut watcher = SaveWatcher::new(root.path(), WatchOptions::new(&["sc"])).unwrap();
        std::fs::rename(&folder, root.path().join("Plate")).unwrap();
        let mut saved = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while saved.is_empty() && Instant::now() < deadline {
            for event in watcher.poll(Duration::from_millis(200)) {
                if let FolderEvent::Saved { path, .. } = event {
                    saved.push(path);
                }
            }
        }
        assert!(saved.iter().any(|p| p.ends_with("Plate.sc")), "{saved:?}");
    }
}
