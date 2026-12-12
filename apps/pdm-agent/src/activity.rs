//! What the always-running agent reports about its local root between requests (M5 part 3): the
//! folder watcher's events, read against the agent's records.
//!
//! - **Report only.** A save never makes this module act. The daemon's automatic check-in of
//!   export files (`auto_checkin`) is the one exception, and it shows in the tray.
//! - **Checked-out files:** unchanged, changed (waiting to be checked in) or missing, and whether a
//!   program has them open.
//! - **A file changed without a check-out** (its read-only attribute was cleared, or a program
//!   wrote over it): a warning, once, until it is back as it was.
//! - **Saved here, not in the PDM:** files of a watched type the agent has no record of.
//! - **CAM job folders:** the job saved, other files written there (a posted program), newest
//!   first. A pinned model copy is checked against the version it pins: the agent's own writes
//!   match and aren't reported; anything else is a warning, since CAM would cut the wrong
//!   geometry.
//! - The watcher can't tell who saved: a file's hash against its record decides "changed", so the
//!   agent's own downloads never show as edits.
//!
//! Events that arrive while the agent can't open its local root are kept (up to a limit) and read
//! when it opens; the checked-out list is rebuilt from the records at every open. Changes made
//! while the agent wasn't running have no event, so at every open each tracked file that isn't
//! checked out is looked at too ([`Activity::look_at_open`]): one that is missing or no longer
//! read-only (copying over a read-only file needs that cleared first) is hashed against its record.
//! A file rewritten and then made read-only again while the agent was stopped shows only in
//! `pdm_status`, which hashes every file.

use pdm_agent_core::cam::CamRecords;
use pdm_agent_core::connector::OpenDocument;
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::lock::{LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::store::{LocalFile, State};
use pdm_agent_core::watch::FolderEvent;
use pdm_agent_core::workspace::{ProgramView, SavedCheck, judge_saved};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Longest list of files saved here but not in the PDM.
const MAX_NOT_IN_PDM: usize = 50;
/// Recent CAM folder lines kept.
const MAX_CAM: usize = 20;
/// Events kept while the local root can't be opened.
const MAX_DEFERRED: usize = 2000;

/// Something worth a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub warning: bool,
    pub title: String,
    pub text: String,
}

impl Note {
    fn warning(title: &str, text: String) -> Note {
        Note { warning: true, title: title.into(), text }
    }
}

/// A checked-out file as the status shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedOutFile {
    pub path: String,
    /// `unchanged`, `changed` or `missing` on disk. `unsaved` when a program has it open with
    /// unsaved changes. `not known` when a program has it open and the agent cannot tell whether
    /// it is saved.
    pub state: &'static str,
    /// Why the state is `unsaved` or `not known`, in words for the user.
    pub note: Option<String>,
    /// The program that has it open, as its lock file says.
    pub open_in: Option<String>,
}

/// The local root, as the status shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Local {
    pub checked_out: Vec<CheckedOutFile>,
    /// `path (changed)` or `path (removed)`.
    pub changed_not_checked_out: Vec<String>,
    pub not_in_pdm: Vec<String>,
    /// Every document a program has open: `(path, by)`.
    pub open: Vec<(String, String)>,
    /// `<time> <path> saved`, newest first.
    pub cam: Vec<String>,
    /// Pinned CAM models that aren't their pinned version any more: `path (pinned vN)`.
    pub cam_models_replaced: Vec<String>,
}

impl Local {
    pub fn json(&self) -> Value {
        json!({
            "checked_out": self.checked_out.iter().map(|f| json!({ "path": f.path, "state": f.state, "note": f.note, "open_in": f.open_in })).collect::<Vec<_>>(),
            "changed_not_checked_out": self.changed_not_checked_out,
            "not_in_pdm": self.not_in_pdm,
            "open": self.open.iter().map(|(p, by)| json!({ "path": p, "by": by })).collect::<Vec<_>>(),
            "cam": self.cam,
            "cam_models_replaced": self.cam_models_replaced,
        })
    }
}

/// What the monitor last read from one connector whose program has files of the local root open.
#[derive(Clone, Debug)]
pub struct ProgramRead {
    pub connector: String,
    /// The connector's file types (lower case, no dot).
    pub extensions: Vec<String>,
    /// The documents the program lists, or why they could not be read.
    pub documents: Result<Vec<OpenDocument>, String>,
    pub reachable_pid: Option<u32>,
}

/// What the agent knows of its local root between requests.
pub struct Activity {
    root: PathBuf,
    cam_dir: Option<ProjectPath>,
    /// Content of files hashed before, by their size and modified time.
    hashes: HashMap<PathBuf, (u64, Option<SystemTime>, String)>,
    /// Tracked files with events that aren't checked out, by key, until they read as recorded.
    touched: BTreeSet<String>,
    /// Of those, the ones already warned about.
    warned: BTreeSet<String>,
    /// Documents open in a program: key, `(path, by, the lock)`.
    open: BTreeMap<String, (String, String, LockState)>,
    /// The monitor's last read of each connector's program, by connector id.
    reads: BTreeMap<String, ProgramRead>,
    not_in_pdm: BTreeMap<String, ProjectPath>,
    cam: VecDeque<String>,
    /// Pinned CAM models whose content is no longer their pinned version: `path (pinned vN)`.
    bad_models: BTreeSet<String>,
    deferred: Vec<FolderEvent>,
}

/// Who has a document open, from its lock.
fn by(state: &LockState) -> String {
    match state {
        LockState::Held(l) => format!("{} ({} on {})", l.app, l.user, l.host),
        LockState::Unreadable(_) => "a program (its lock file doesn't read)".into(),
        LockState::Absent => String::new(),
    }
}

impl Activity {
    pub fn new(root: &Path, cam_dir: Option<ProjectPath>) -> Activity {
        Activity {
            root: root.to_path_buf(),
            cam_dir,
            hashes: HashMap::new(),
            touched: BTreeSet::new(),
            warned: BTreeSet::new(),
            open: BTreeMap::new(),
            reads: BTreeMap::new(),
            not_in_pdm: BTreeMap::new(),
            cam: VecDeque::new(),
            bad_models: BTreeSet::new(),
            deferred: Vec::new(),
        }
    }

    /// Keep events for when the local root opens. The oldest go first past the limit; lock
    /// changes are always kept, since a missed "closed" would show a file open for good.
    pub fn defer(&mut self, events: Vec<FolderEvent>) {
        self.deferred.extend(events);
        if self.deferred.len() > MAX_DEFERRED {
            let over = self.deferred.len() - MAX_DEFERRED;
            let mut dropped = 0;
            self.deferred.retain(|e| {
                if dropped < over && !matches!(e, FolderEvent::LockChanged { .. }) {
                    dropped += 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// A pinned CAM model against the version it pins: listed, and warned about once, when it
    /// isn't that version; cleared when it is again.
    fn check_model(&mut self, model: &ProjectPath, sha: &str, number: u32, notes: &mut Vec<Note>) {
        let now_sha = sha256_file(&model.to_local(&self.root)).map(|(s, _)| s).ok();
        let prefix = format!("{model} (");
        if now_sha.as_deref() == Some(sha) {
            self.bad_models.retain(|l| !l.starts_with(&prefix));
            return;
        }
        if self.bad_models.insert(format!("{model} (pinned v{number})")) {
            let what = if now_sha.is_some() { "is no longer the checked-in version" } else { "is missing; it was the checked-in version" };
            notes.push(Note::warning(
                "A CAM model was replaced",
                format!("{model} {what} {number} it was pinned to. `pdm-agent cam-post` refuses the job until it is re-pinned with `pdm-agent cam-refresh`."),
            ));
        }
    }

    /// At an open, for what changed while the agent wasn't watching (no event came): tracked files
    /// that aren't checked out and are missing or writable are looked at in the next summary, and
    /// every pinned CAM model is checked against the version it pins.
    pub fn look_at_open(&mut self, state: &State) -> Vec<Note> {
        for (key, lf) in state.files.iter().filter(|(_, lf)| !lf.checked_out) {
            let suspect = match std::fs::metadata(lf.path.to_local(&self.root)) {
                Ok(m) => !m.permissions().readonly(),
                Err(_) => true,
            };
            if suspect {
                self.touched.insert(key.clone());
            }
        }
        let mut notes = Vec::new();
        let records = CamRecords::load(&self.root).unwrap_or_default();
        for j in records.jobs.values() {
            self.check_model(&j.model, &j.model_sha256, j.number, &mut notes);
            if let Some(pin) = &j.pinned {
                self.check_model(pin, j.version_digest(), j.number, &mut notes);
            }
        }
        notes
    }

    /// The events kept while the root couldn't be opened.
    pub fn take_deferred(&mut self) -> Vec<FolderEvent> {
        std::mem::take(&mut self.deferred)
    }

    /// Keep `read`, in place of an earlier one from the same connector.
    pub fn set_program_read(&mut self, read: ProgramRead) {
        self.reads.insert(read.connector.clone(), read);
    }

    /// Forget every read. `true` when there was one.
    pub fn clear_program_reads(&mut self) -> bool {
        let had = !self.reads.is_empty();
        self.reads.clear();
        had
    }

    /// Whether a program has a file of the local root open now (a live lock).
    pub fn any_open(&self) -> bool {
        let now = now_secs();
        self.open.values().any(|(_, _, lock)| lock.is_open(now))
    }

    /// The local files that a program has open now.
    pub fn open_files(&self) -> Vec<PathBuf> {
        let now = now_secs();
        self.open
            .values()
            .filter(|(_, _, lock)| lock.is_open(now))
            .filter_map(|(path, _, _)| ProjectPath::new(path).ok())
            .map(|p| p.to_local(&self.root))
            .collect()
    }

    /// A checked-out file that a program has open, judged against the monitor's last read of that
    /// program. The state and the note for the status.
    fn judge_open(&self, lf: &LocalFile, disk: &'static str, lock: &LockState, now: u64) -> (&'static str, Option<String>) {
        let ext = lf.path.file_name().rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        let Some(read) = self.reads.values().find(|r| ext.as_ref().is_some_and(|e| r.extensions.contains(e))) else {
            return ("not known", Some("not known if it is saved: the agent has not asked the program yet".into()));
        };
        let program = match lock {
            LockState::Held(info) => info.app.clone(),
            _ => read.connector.clone(),
        };
        let view = ProgramView {
            connector: &read.connector,
            lock: Some(lock),
            documents: read.documents.as_deref().map_err(Clone::clone),
            reachable_pid: read.reachable_pid,
            other_windows: None,
        };
        match judge_saved(&lf.path.to_local(&self.root), &view, now) {
            SavedCheck::Unsaved { .. } => ("unsaved", Some(format!("unsaved changes in {program}. Save it before you check it in."))),
            SavedCheck::Saved => (disk, None),
            SavedCheck::CantTell(why) => ("not known", Some(format!("not known if it is saved: {why}"))),
        }
    }

    fn under_cam(&self, path: &ProjectPath) -> bool {
        self.cam_dir.as_ref().is_some_and(|d| path.key().starts_with(&format!("{}/", d.key())))
    }

    /// Read the watcher's events against the records. `now` labels CAM lines.
    pub fn on_events(&mut self, state: &State, events: &[FolderEvent], now: &str) -> Vec<Note> {
        let mut notes = Vec::new();
        // The pinned model copies, read once per batch when a CAM folder event needs them.
        let mut pinned: Option<BTreeMap<String, (String, u32)>> = None;
        for event in events {
            match event {
                FolderEvent::Saved { path, .. } => {
                    let Some(pp) = ProjectPath::from_local(&self.root, path) else { continue };
                    let key = pp.key();
                    match state.files.get(&key) {
                        Some(lf) => {
                            self.not_in_pdm.remove(&key);
                            if !lf.checked_out {
                                self.touched.insert(key);
                            }
                        }
                        None if self.under_cam(&pp) => {
                            let models = pinned.get_or_insert_with(|| {
                                let mut models = BTreeMap::new();
                                if let Ok(r) = CamRecords::load(&self.root) {
                                    for j in r.jobs.values() {
                                        models.insert(j.model.key(), (j.model_sha256.clone(), j.number));
                                        if let Some(pin) = &j.pinned {
                                            models.insert(pin.key(), (j.version_digest().to_string(), j.number));
                                        }
                                    }
                                }
                                models
                            });
                            match models.get(&key).cloned() {
                                // A pinned model is only ever the checked-in version: a different
                                // one there would have CAM cut the wrong geometry.
                                Some((sha, number)) => self.check_model(&pp, &sha, number, &mut notes),
                                None => {
                                    let time = now.get(11..19).unwrap_or(now);
                                    self.cam.push_front(format!("{time} {pp} saved"));
                                    self.cam.truncate(MAX_CAM);
                                }
                            }
                        }
                        None => {
                            if self.not_in_pdm.len() < MAX_NOT_IN_PDM || self.not_in_pdm.contains_key(&key) {
                                self.not_in_pdm.insert(key, pp);
                            }
                        }
                    }
                }
                FolderEvent::Removed { path } => {
                    let Some(pp) = ProjectPath::from_local(&self.root, path) else { continue };
                    let key = pp.key();
                    self.not_in_pdm.remove(&key);
                    self.hashes.remove(path);
                    if state.files.get(&key).is_some_and(|lf| !lf.checked_out) {
                        self.touched.insert(key);
                    }
                }
                FolderEvent::LockChanged { document, state: lock } => {
                    let Some(pp) = ProjectPath::from_local(&self.root, document) else { continue };
                    if lock.is_open(now_secs()) {
                        self.open.insert(pp.key(), (pp.to_string(), by(lock), lock.clone()));
                    } else {
                        self.open.remove(&pp.key());
                    }
                }
                FolderEvent::SidecarChanged { .. } => {}
                FolderEvent::Error(e) => notes.push(Note::warning("Folder watcher", e.clone())),
            }
        }
        notes
    }

    /// A local copy's state against its record: `unchanged`, `changed` or `missing`.
    fn local_state(&mut self, lf: &LocalFile) -> &'static str {
        let file = lf.path.to_local(&self.root);
        let Ok(meta) = std::fs::metadata(&file) else {
            self.hashes.remove(&file);
            return "missing";
        };
        if !meta.is_file() {
            return "missing";
        }
        let stamp = (meta.len(), meta.modified().ok());
        let sha = match self.hashes.get(&file) {
            Some((len, modified, sha)) if (*len, *modified) == stamp => sha.clone(),
            _ => match sha256_file(&file) {
                Ok((sha, _)) => {
                    self.hashes.insert(file, (stamp.0, stamp.1, sha.clone()));
                    sha
                }
                // Something has it open for writing: it is being changed.
                Err(_) => return "changed",
            },
        };
        if sha == lf.sha256 { "unchanged" } else { "changed" }
    }

    /// The local root as it stands, and the warnings that are new since the last summary.
    pub fn summary(&mut self, state: &State) -> (Local, Vec<Note>) {
        let mut local = Local::default();
        let mut notes = Vec::new();
        let now = now_secs();
        for lf in state.files.values().filter(|lf| lf.checked_out) {
            let disk = self.local_state(lf);
            let key = lf.path.key();
            let open_in = self.open.get(&key).map(|(_, by, _)| by.clone());
            // A file on disk that is missing has nothing a program could save.
            let (st, note) = match self.open.get(&key) {
                Some((_, _, lock)) if disk != "missing" && lock.is_open(now) => self.judge_open(lf, disk, lock, now),
                _ => (disk, None),
            };
            local.checked_out.push(CheckedOutFile { path: lf.path.to_string(), state: st, note, open_in });
        }
        for key in self.touched.clone() {
            let Some(lf) = state.files.get(&key).filter(|lf| !lf.checked_out) else {
                self.touched.remove(&key);
                self.warned.remove(&key);
                continue;
            };
            match self.local_state(lf) {
                "unchanged" => {
                    self.touched.remove(&key);
                    self.warned.remove(&key);
                }
                st => {
                    let how = if st == "missing" { "removed" } else { "changed" };
                    local.changed_not_checked_out.push(format!("{} ({how})", lf.path));
                    if self.warned.insert(key) {
                        notes.push(Note::warning(
                            "Changed without a check-out",
                            format!("{} was {how} here, but it isn't checked out. Check it out to keep the change; getting the latest version replaces it.", lf.path),
                        ));
                    }
                }
            }
        }
        let root = self.root.clone();
        self.not_in_pdm.retain(|key, pp| !state.files.contains_key(key) && pp.to_local(&root).is_file());
        local.not_in_pdm = self.not_in_pdm.values().map(ToString::to_string).collect();
        local.open = self.open.values().map(|(path, by, _)| (path.clone(), by.clone())).collect();
        local.cam = self.cam.iter().cloned().collect();
        local.cam_models_replaced = self.bad_models.iter().cloned().collect();
        (local, notes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_core::cam::CamJob;
    use pdm_agent_core::hash::sha256_bytes;
    use pdm_agent_core::lock::LockInfo;

    fn p(s: &str) -> ProjectPath {
        ProjectPath::new(s).unwrap()
    }

    fn record(state: &mut State, path: &str, bytes: &[u8], checked_out: bool) {
        state.put(LocalFile {
            path: p(path),
            item: format!("item-{path}"),
            version: "v1".into(),
            number: 1,
            sha256: sha256_bytes(bytes),
            checked_out,
            design: pdm_agent_core::store::DesignRecord::Unknown,
            properties: Default::default(),
        });
    }

    fn saved(root: &Path, path: &str) -> FolderEvent {
        FolderEvent::Saved { path: p(path).to_local(root), sha256: String::new(), len: 0 }
    }

    const NOW: &str = "2026-11-24T14:02:03Z";

    #[test]
    fn checked_out_files_show_changed_and_open_and_the_agents_own_writes_dont() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut state = State::default();
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("A/Plate.sc"), b"v1").unwrap();
        std::fs::write(root.join("A/Bracket.sc"), b"v1").unwrap();
        record(&mut state, "A/Plate.sc", b"v1", true);
        record(&mut state, "A/Bracket.sc", b"v1", true);
        let mut a = Activity::new(root, None);
        let (local, notes) = a.summary(&state);
        assert!(notes.is_empty());
        assert_eq!(local.checked_out.iter().map(|f| f.state).collect::<Vec<_>>(), ["unchanged", "unchanged"]);

        // Edited and open in SolidCraft.
        std::fs::write(root.join("A/Plate.sc"), b"v1 with an edit").unwrap();
        let lock = LockState::Held(LockInfo {
            user: "designer".into(),
            host: "PC1".into(),
            app: "SolidCraft 0.47.0".into(),
            opened: now_secs(),
            refreshed: now_secs(),
            stale_after: 180,
            pid: None,
        });
        let events = [saved(root, "A/Plate.sc"), FolderEvent::LockChanged { document: root.join("A").join("Plate.sc"), state: lock }];
        assert!(a.on_events(&state, &events, NOW).is_empty());
        let (local, notes) = a.summary(&state);
        assert!(notes.is_empty(), "editing a checked-out file is the normal case: {notes:?}");
        let plate = local.checked_out.iter().find(|f| f.path == "A/Plate.sc").unwrap();
        // Open, and the program has not been asked yet: whether it is saved is not known.
        assert_eq!(plate.state, "not known");
        assert!(plate.note.as_deref().is_some_and(|n| n.contains("has not asked")), "{plate:?}");
        assert_eq!(plate.open_in.as_deref(), Some("SolidCraft 0.47.0 (designer on PC1)"));
        assert_eq!(local.open.len(), 1);

        // Checked in (the agent records the new content): unchanged again, with no event at all.
        record(&mut state, "A/Plate.sc", b"v1 with an edit", true);
        let (local, _) = a.summary(&state);
        // Still open in its program (no close event yet), so the program's answer is still unknown.
        assert_eq!(local.checked_out.iter().find(|f| f.path == "A/Plate.sc").unwrap().state, "not known");

        // Closed.
        a.on_events(&state, &[FolderEvent::LockChanged { document: root.join("A/Plate.sc"), state: LockState::Absent }], NOW);
        assert!(a.summary(&state).0.open.is_empty());

        // Removed.
        std::fs::remove_file(root.join("A/Bracket.sc")).unwrap();
        let (local, _) = a.summary(&state);
        assert_eq!(local.checked_out.iter().find(|f| f.path == "A/Bracket.sc").unwrap().state, "missing");
    }

    #[test]
    fn a_change_without_a_check_out_is_warned_once_until_it_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut state = State::default();
        std::fs::write(root.join("Hinge.sc"), b"v1").unwrap();
        record(&mut state, "Hinge.sc", b"v1", false);
        let mut a = Activity::new(root, None);

        // The agent's own write of the recorded content (a get) is no change.
        a.on_events(&state, &[saved(root, "Hinge.sc")], NOW);
        let (local, notes) = a.summary(&state);
        assert!(local.changed_not_checked_out.is_empty() && notes.is_empty(), "{local:?} {notes:?}");

        std::fs::write(root.join("Hinge.sc"), b"edited without a check-out").unwrap();
        a.on_events(&state, &[saved(root, "Hinge.sc")], NOW);
        let (local, notes) = a.summary(&state);
        assert_eq!(local.changed_not_checked_out, ["Hinge.sc (changed)"]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].warning && notes[0].text.contains("isn't checked out"), "{notes:?}");

        // Saved again: still listed, not warned again.
        a.on_events(&state, &[saved(root, "Hinge.sc")], NOW);
        let (local, notes) = a.summary(&state);
        assert_eq!(local.changed_not_checked_out.len(), 1);
        assert!(notes.is_empty());

        // Put back as recorded: gone from the list, and a later change is warned again.
        std::fs::write(root.join("Hinge.sc"), b"v1").unwrap();
        a.on_events(&state, &[saved(root, "Hinge.sc")], NOW);
        assert!(a.summary(&state).0.changed_not_checked_out.is_empty());
        std::fs::remove_file(root.join("Hinge.sc")).unwrap();
        a.on_events(&state, &[FolderEvent::Removed { path: root.join("Hinge.sc") }], NOW);
        let (local, notes) = a.summary(&state);
        assert_eq!(local.changed_not_checked_out, ["Hinge.sc (removed)"]);
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn a_change_made_while_not_watching_is_found_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut state = State::default();
        for (name, bytes) in [("Kept.sc", b"v1" as &[u8]), ("Swapped.sc", b"v1"), ("Gone.sc", b"v1")] {
            std::fs::write(root.join(name), bytes).unwrap();
            record(&mut state, name, bytes, false);
        }
        // As the agent leaves them: read-only.
        for name in ["Kept.sc", "Swapped.sc", "Gone.sc"] {
            let mut perm = std::fs::metadata(root.join(name)).unwrap().permissions();
            perm.set_readonly(true);
            std::fs::set_permissions(root.join(name), perm).unwrap();
        }
        // While no agent watched: one swapped (read-only cleared to write it), one deleted.
        let swapped = root.join("Swapped.sc");
        let mut perm = std::fs::metadata(&swapped).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&swapped, perm).unwrap();
        std::fs::write(&swapped, b"some other part").unwrap();
        let mut gone = std::fs::metadata(root.join("Gone.sc")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        gone.set_readonly(false);
        std::fs::set_permissions(root.join("Gone.sc"), gone).unwrap();
        std::fs::remove_file(root.join("Gone.sc")).unwrap();

        let mut a = Activity::new(root, None);
        assert!(a.look_at_open(&state).is_empty(), "no CAM jobs here");
        let (local, notes) = a.summary(&state);
        assert_eq!(local.changed_not_checked_out, ["Gone.sc (removed)", "Swapped.sc (changed)"]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        let mut perm = std::fs::metadata(&swapped).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&swapped, perm).unwrap();
        let mut perm = std::fs::metadata(root.join("Kept.sc")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(root.join("Kept.sc"), perm).unwrap();
    }

    #[test]
    fn untracked_saves_and_cam_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = State::default();
        let job = p("CAM/A/Plate/Plate.camproj");
        let model = p("CAM/A/Plate/model/Plate.sc");
        let mut records = CamRecords::default();
        records.jobs.insert(
            job.key(),
            CamJob {
                job: job.clone(),
                piece: p("A/Plate.sc"),
                item: "i".into(),
                version: "v".into(),
                number: 1,
                model: model.clone(),
                model_sha256: String::new(),
                connector: "camcraft".into(),
                built: Value::Null,
                at: 0,
                template: None,
                posts: Vec::new(),
                machines: Vec::new(),
                version_sha256: String::new(),
                pinned: None,
                step_reason: None,
            },
        );
        records.save(root).unwrap();
        for f in ["New.sc", "CAM/A/Plate/Plate.camproj", "CAM/A/Plate/Plate.sbp", "CAM/A/Plate/model/Plate.sc"] {
            let path = p(f).to_local(root);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let mut a = Activity::new(root, Some(p("CAM")));
        let events: Vec<FolderEvent> =
            ["New.sc", "CAM/A/Plate/Plate.camproj", "CAM/A/Plate/model/Plate.sc", "CAM/A/Plate/Plate.sbp"].iter().map(|f| saved(root, f)).collect();
        let notes = a.on_events(&state, &events, NOW);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].warning && notes[0].text.contains("no longer the checked-in version 1"), "{notes:?}");
        let (local, notes) = a.summary(&state);
        assert!(notes.is_empty());
        assert_eq!(local.not_in_pdm, ["New.sc"]);
        assert_eq!(local.cam, ["14:02:03 CAM/A/Plate/Plate.sbp saved", "14:02:03 CAM/A/Plate/Plate.camproj saved"], "the pinned model isn't a CAM line");

        // Deleted, or added to the PDM: no longer "not in the PDM".
        std::fs::remove_file(root.join("New.sc")).unwrap();
        assert!(a.summary(&state).0.not_in_pdm.is_empty());

        // The pinned model above didn't match its record (an empty hash), so it was flagged once.
        let (local, _) = a.summary(&state);
        assert_eq!(local.cam_models_replaced, ["CAM/A/Plate/model/Plate.sc (pinned v1)"]);
        let notes = a.on_events(&state, &[saved(root, "CAM/A/Plate/model/Plate.sc")], NOW);
        assert!(notes.is_empty(), "warned once");
        // Put back as pinned (the record's content): no longer flagged, and not a CAM line.
        records.jobs.get_mut(&job.key()).unwrap().model_sha256 = sha256_bytes(b"x");
        records.save(root).unwrap();
        let notes = a.on_events(&state, &[saved(root, "CAM/A/Plate/model/Plate.sc")], NOW);
        assert!(notes.is_empty());
        let (local, _) = a.summary(&state);
        assert!(local.cam_models_replaced.is_empty() && local.cam.len() == 2, "{local:?}");

        // Replaced while no agent watched: found when the agent opens, and again after a restart.
        std::fs::write(model.to_local(root), b"another part").unwrap();
        let mut fresh = Activity::new(root, Some(p("CAM")));
        let notes = fresh.look_at_open(&state);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].text.contains("cam-post` refuses"), "{notes:?}");
        assert_eq!(fresh.summary(&state).0.cam_models_replaced, ["CAM/A/Plate/model/Plate.sc (pinned v1)"]);
        std::fs::remove_file(model.to_local(root)).unwrap();
        let notes = Activity::new(root, Some(p("CAM"))).look_at_open(&state);
        assert!(notes[0].text.contains("is missing"), "{notes:?}");
    }

    #[test]
    fn events_kept_while_closed_keep_every_lock_change() {
        let mut a = Activity::new(Path::new("C:/PDM"), None);
        let lock = FolderEvent::LockChanged { document: PathBuf::from("C:/PDM/A.sc"), state: LockState::Absent };
        a.defer(vec![lock.clone()]);
        a.defer((0..MAX_DEFERRED + 10).map(|i| FolderEvent::Removed { path: PathBuf::from(format!("C:/PDM/{i}.sc")) }).collect());
        let kept = a.take_deferred();
        assert_eq!(kept.len(), MAX_DEFERRED);
        assert_eq!(kept[0], lock);
        assert!(a.take_deferred().is_empty());
    }

    fn held_lock(app: &str, pid: u32) -> LockState {
        LockState::Held(LockInfo { user: "designer".into(), host: "PC1".into(), app: app.into(), opened: now_secs(), refreshed: now_secs(), stale_after: 180, pid: Some(pid) })
    }

    fn read_of(documents: Result<Vec<OpenDocument>, String>, reachable_pid: Option<u32>) -> ProgramRead {
        ProgramRead { connector: "solidcraft".into(), extensions: vec!["sc".into()], documents, reachable_pid }
    }

    fn tab(name: &str, dirty: bool) -> OpenDocument {
        OpenDocument { name: name.into(), path: None, dirty: Some(dirty), read_only: None, active: true }
    }

    /// A checked-out `A/Bracket.sc` (recorded as `v1`), whose lock is fed in as an event.
    fn bracket_open_in(app: &str, pid: u32) -> (tempfile::TempDir, State, Activity) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = State::default();
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("A/Bracket.sc"), b"v1").unwrap();
        record(&mut state, "A/Bracket.sc", b"v1", true);
        let mut a = Activity::new(&root, None);
        let event = FolderEvent::LockChanged { document: root.join("A/Bracket.sc"), state: held_lock(app, pid) };
        a.on_events(&state, &[event], NOW);
        (dir, state, a)
    }

    fn bracket(a: &mut Activity, state: &State) -> CheckedOutFile {
        a.summary(state).0.checked_out.into_iter().find(|f| f.path == "A/Bracket.sc").unwrap()
    }

    #[test]
    fn an_open_file_without_a_read_is_not_known() {
        let (_dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 10);
        let f = bracket(&mut a, &state);
        assert_eq!(f.state, "not known");
        assert!(f.note.unwrap().contains("has not asked"));
    }

    #[test]
    fn a_dirty_tab_in_the_reachable_window_is_unsaved_and_the_note_names_the_program() {
        let (_dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 10);
        a.set_program_read(read_of(Ok(vec![tab("Bracket", true)]), Some(10)));
        let f = bracket(&mut a, &state);
        assert_eq!(f.state, "unsaved");
        assert_eq!(f.note.as_deref(), Some("unsaved changes in SolidCraft 0.57.0. Save it before you check it in."));
        assert_eq!(f.open_in.as_deref(), Some("SolidCraft 0.57.0 (designer on PC1)"));
    }

    #[test]
    fn a_clean_tab_with_the_file_changed_on_disk_is_changed_without_a_note() {
        let (dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 10);
        a.set_program_read(read_of(Ok(vec![tab("Bracket", false)]), Some(10)));
        std::fs::write(dir.path().join("A/Bracket.sc"), b"v1 with an edit").unwrap();
        let f = bracket(&mut a, &state);
        assert_eq!((f.state, f.note), ("changed", None));
    }

    #[test]
    fn a_program_that_cannot_list_its_documents_is_not_known_with_its_words() {
        let (_dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 10);
        a.set_program_read(read_of(Err("solidcraft: busy".into()), Some(10)));
        let f = bracket(&mut a, &state);
        assert_eq!(f.state, "not known");
        assert!(f.note.unwrap().contains("busy"));
    }

    #[test]
    fn a_lock_from_an_unreachable_window_is_not_known() {
        let (_dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 11);
        a.set_program_read(read_of(Ok(vec![tab("Bracket", false)]), Some(10)));
        let f = bracket(&mut a, &state);
        assert_eq!(f.state, "not known");
        assert!(f.note.unwrap().contains("cannot reach (process 11)"));
    }

    #[test]
    fn a_closed_file_is_back_to_its_disk_state_and_nothing_is_open() {
        let (dir, state, mut a) = bracket_open_in("SolidCraft 0.57.0", 10);
        assert!(a.any_open());
        assert_eq!(a.open_files(), vec![dir.path().join("A").join("Bracket.sc")]);
        a.on_events(&state, &[FolderEvent::LockChanged { document: dir.path().join("A/Bracket.sc"), state: LockState::Absent }], NOW);
        let f = bracket(&mut a, &state);
        assert_eq!((f.state, f.note), ("unchanged", None));
        assert!(!a.any_open());
        assert!(a.open_files().is_empty());
    }

    #[test]
    fn a_program_read_is_kept_once_per_connector_and_cleared() {
        let mut a = Activity::new(Path::new("C:/PDM"), None);
        a.set_program_read(read_of(Ok(Vec::new()), None));
        a.set_program_read(read_of(Ok(vec![tab("Bracket", true)]), Some(10)));
        assert_eq!(a.reads.len(), 1);
        assert_eq!(a.reads["solidcraft"].reachable_pid, Some(10));
        assert!(a.clear_program_reads());
        assert!(!a.clear_program_reads());
    }
}
