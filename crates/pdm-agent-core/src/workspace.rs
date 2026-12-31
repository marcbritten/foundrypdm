//! Check-out, check-in, undo check-out, add, get latest and status, for any file type.
//!
//! The flows use only the [`Server`] trait and the connectors' operations, never one program:
//! - **Check-out** takes the lease, brings the local copy up to the current version unless it
//!   holds changes, makes it writable, and fetches linked files that aren't local yet.
//! - **Check-in** first makes sure the file is saved. It asks the connector for the file's type
//!   (`open_documents`), and when no connector can tell, it asks the user to confirm. Then it
//!   uploads with the version it started from (the server refuses a stale base), and makes the
//!   file read-only again.
//! - **Undo check-out** gives the lease back. Local changes are kept unless asked to discard them. A discard first moves the changed file to `.pdm-agent/recovered/<UTC time>/<project path>`.
//! - **Export files** (a connector with a sidecar) are saved when their sidecar names their
//!   SHA-256. Their design check reads the sidecar. A check-in note names the program's version.
//!   Each new version keeps the sidecar's design and version as item properties.
//!
//! The read-only attribute is a hint for the user and the programs. The lock is the server's
//! lease and its stale-base check.

use crate::connector::{OpenDocument, Operation};
use crate::export::{SidecarRead, SidecarSpec, property_key, property_text, property_value};
use crate::fsutil::{file_error, make_folder, read_file, replace_file, replace_file_keeping_old, set_read_only};
use crate::links::{DesignLinks, RealPath, real_path, shown_path};
use crate::hash::{sha256_bytes, sha256_file};
use crate::lock::{LockConvention, LockState, now_secs};
use crate::paths::{ProjectPath, same_file};
use crate::props::{Conflict, DESCRIPTION, DesignProperties, PART_NUMBER, Side};
use crate::registry::Registry;
use crate::server::{Holder, Item, ItemFields, Link, PathCheck, Server, ServerError, Uses, Version};
use crate::stamp::{DesignStamp, StampRead};
use crate::store::{DesignRecord, LocalFile, State};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod design_links;
mod design_props;
mod import;
pub use design_links::{LinkPlan, ReferenceNote};
pub use import::{FileCheck, Imported, Plan, Skip, stops_run};
pub use design_props::{KeyView, PropertiesView, PropertyNote};

/// The folder under `.pdm-agent/` that keeps the changed files a discard moved aside.
pub const RECOVERED_DIR: &str = "recovered";

/// Why a flow stopped. Nothing was changed on the server unless the message says so.
#[derive(Debug)]
pub enum WorkspaceError {
    NotUnderRoot(PathBuf),
    NotInPdm(ProjectPath),
    AlreadyInPdm(ProjectPath),
    NotCheckedOut(ProjectPath),
    CheckedOut(ProjectPath),
    /// The local file has changes this step would lose.
    LocalChanges(ProjectPath),
    /// The local file differs from its version, and this user doesn't have it checked out.
    ChangedWithoutCheckOut(ProjectPath),
    /// A file the agent has no record of is at the item's place, with other content.
    Untracked(ProjectPath),
    /// The project of the path is not on the PDM server. Nothing was changed on this computer.
    NoProject { path: ProjectPath, project: String },
    /// The PDM server refuses the path, for `why`. Nothing was changed on this computer.
    PathRefused { path: ProjectPath, why: String },
    /// The file has no bytes, so it can't be added. Nothing was changed.
    Empty(ProjectPath),
    /// A file links files that are not ready: changed here or on the server, or open in a program.
    /// Nothing was added or checked in.
    LinkedNotReady { path: ProjectPath, changed: Vec<ProjectPath>, open: Vec<ProjectPath> },
    /// The agent added these files to the PDM first, because `path` links them, and then the step
    /// failed.
    AfterAdding { path: ProjectPath, added: Vec<ProjectPath>, error: Box<WorkspaceError> },
    /// Another agent process is using this local root.
    Busy(PathBuf),
    /// The local root's check-outs belong to another account than the one signed in.
    OtherAccount { recorded: String, now: String },
    /// A program has the file open (its lock file says so), so it isn't replaced under it.
    OpenInProgram { path: ProjectPath, by: String },
    /// A program has it open with unsaved changes.
    Unsaved { path: ProjectPath, document: String, connector: String },
    /// No program could tell whether it is saved, and the user didn't confirm it.
    NotConfirmedSaved { path: ProjectPath, why: String },
    /// The file isn't the design it was checked out as (its PDM stamp differs or is gone).
    OtherDesign { path: ProjectPath, why: String },
    /// The design's stamp couldn't be read, or couldn't be written when adding.
    Stamp { path: ProjectPath, why: String },
    /// Design properties changed in the design and on the server, and the user did not choose
    /// which value to keep. Nothing was checked in.
    PropertyConflict { path: ProjectPath, conflicts: Vec<Conflict> },
    /// The design's part number is another item's, and it follows an expression, so the agent
    /// can't change it. Nothing was added.
    PartNumberTaken { path: ProjectPath, number: String },
    Missing(ProjectPath),
    /// The path is a link (a symlink, a junction or a path through a folder link) to another
    /// file. Nothing was added.
    Linked { path: ProjectPath, real: String },
    /// A lease change that the file's state or the lease doesn't allow. Nothing was changed on the
    /// server, with one exception: a take-over released the lease on the other computer, and the
    /// check-out here then failed. `why` says so, and nobody holds the lease.
    LeaseRefused { path: ProjectPath, why: String },
    Server(ServerError),
    Io(String),
    /// The undo failed after the changed file was moved aside. The copy is safe at `kept`.
    KeptCopy { kept: PathBuf, cause: Box<WorkspaceError> },
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use WorkspaceError::*;
        match self {
            NotUnderRoot(p) => write!(f, "{} isn't under the local root", p.display()),
            NotInPdm(p) => write!(f, "{p} isn't in the PDM; add it first"),
            AlreadyInPdm(p) => write!(f, "{p} is already in the PDM"),
            NotCheckedOut(p) => write!(f, "{p} isn't checked out by you"),
            CheckedOut(p) => write!(f, "{p} is checked out by you; check it in or undo the check-out first"),
            LocalChanges(p) => write!(f, "{p} has local changes that this would lose; check it in, or undo the check-out and discard them"),
            ChangedWithoutCheckOut(p) => write!(
                f,
                "{p} was changed on this computer without a check-out; keep a copy of it elsewhere, then get the latest version"
            ),
            Busy(root) => write!(
                f,
                "another pdm-agent process is using {} (one process per local root); if it is the always-running agent, use its MCP tools or stop it with `pdm-agent stop`",
                root.display()
            ),
            OtherAccount { recorded, now } => write!(
                f,
                "this local root's check-outs belong to {recorded}, but the agent is signed in as {now}; sign in as {recorded}, or use another local root"
            ),
            Untracked(p) => write!(
                f,
                "a file the agent has no record of is already at {p}, with other content; move it elsewhere, then try again"
            ),
            NoProject { path, project } => {
                if path.as_str().contains('/') {
                    write!(f, "project {project:?} is not on the PDM server, so {path} was not added. Projects are made in the portal first")
                } else {
                    write!(
                        f,
                        "{path} is in the local root, not in a project folder. Put it in the folder of a project. Projects are made in the portal first"
                    )
                }
            }
            PathRefused { path, why } => write!(f, "the PDM server does not take the path {path}: {why}"),
            Empty(p) => write!(f, "{p} is empty (0 bytes), so it was not added"),
            LinkedNotReady { path, changed, open } => {
                let list = |paths: &[ProjectPath]| paths.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
                let mut text = format!("{path} links files that are not ready.");
                if !changed.is_empty() {
                    text.push_str(&format!(" Check in or get the latest of these first: {}.", list(changed)));
                }
                if !open.is_empty() {
                    text.push_str(&format!(" Close these in their program first: {}.", list(open)));
                }
                write!(f, "{text}")
            }
            AfterAdding { path, added, error } => {
                let list: Vec<String> = added.iter().map(ToString::to_string).collect();
                let text = error.to_string();
                let stop = if text.ends_with('.') { "" } else { "." };
                write!(
                    f,
                    "{text}{stop} The agent had added {} to the PDM first, because {path} links them. They stay in the PDM.",
                    list.join(", ")
                )
            }
            OpenInProgram { path, by } => write!(f, "{path} is open ({by}); close it there first"),
            OtherDesign { path, why } => write!(
                f,
                "{path} isn't the design it was checked out as: {why}. Nothing was checked in. If it really is the next version of {path}, check it in with `pdm-agent checkin \"{path}\" --other-design`"
            ),
            Stamp { path, why } => write!(f, "{path}: the PDM stamp in the design: {why}"),
            PropertyConflict { path, conflicts } => {
                let list: Vec<String> =
                    conflicts.iter().map(|c| format!("{} (design \"{}\", server \"{}\")", c.key, c.design, c.server)).collect();
                write!(
                    f,
                    "{path}: these design properties changed in the design and on the server: {}. Nothing was checked in. Choose which value to keep, then check in again",
                    list.join(", ")
                )
            }
            PartNumberTaken { path, number } => write!(
                f,
                "{path}: part number {number} is another item's, and the design's part number follows an expression, so the agent can't change it. Change the expression, then add again. Nothing was added"
            ),
            Unsaved { path, document, connector } => {
                write!(f, "{path} has unsaved changes in {connector} (\"{document}\"); save it, then check it in")
            }
            NotConfirmedSaved { path, why } => write!(f, "can't tell whether {path} is saved ({why}); save it and confirm"),
            Missing(p) => write!(f, "{p} isn't on this computer"),
            Linked { path, real } => write!(
                f,
                "{path} is a link (a symlink, a junction, or a path through a folder link) to {real}, so it was not added. Add the real file instead"
            ),
            LeaseRefused { path, why } => write!(f, "{path} {why}"),
            Server(e) => write!(f, "{e}"),
            Io(e) => write!(f, "{e}"),
            KeptCopy { kept, cause } => write!(f, "{cause}. Your changed copy is in {}", kept.display()),
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl From<ServerError> for WorkspaceError {
    fn from(e: ServerError) -> Self {
        WorkspaceError::Server(e)
    }
}

impl From<std::io::Error> for WorkspaceError {
    fn from(e: std::io::Error) -> Self {
        WorkspaceError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, WorkspaceError>;

/// What a check-out did.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckedOut {
    pub path: PathBuf,
    pub number: u32,
    /// The local file held changes made on version `n`, older than the current one. They were
    /// kept, and check-in will be refused as a stale base until they are merged.
    pub kept_changes_from: Option<u32>,
    /// What the design property step did.
    pub properties: PropertyNote,
}

/// What a check-in did.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckIn {
    NewVersion(Version),
    /// The file was the same as its version: no new version, the lease was given back (unless kept).
    Unchanged,
}

/// The choice of which side keeps a design property that changed on both sides: it gets the
/// conflicts, and answers the side to keep for each key (`None` stops the check-in).
pub type Chooser<'a> = dyn FnMut(&ProjectPath, &[Conflict]) -> Option<BTreeMap<String, Side>> + 'a;

/// What a check-in did, with its design property step and its reference step.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckedIn {
    pub result: CheckIn,
    pub properties: PropertyNote,
    /// The references of the new version (the default when no new version was made).
    pub references: ReferenceNote,
}

/// How an add treats the design it adds.
///
/// With `design_writes` false, the add reads the design's values and sends them, and writes nothing
/// into the design (no stamp, no part number).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddMode {
    pub design_writes: bool,
}

impl Default for AddMode {
    fn default() -> Self {
        Self { design_writes: true }
    }
}

/// What [`Workspace::add_noting`] did.
#[derive(Debug, Clone)]
pub struct Added {
    pub item: Item,
    pub properties: PropertyNote,
    pub references: ReferenceNote,
}

/// What [`Workspace::put_generated`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Generated {
    /// A new item, version 1.
    Added(Item),
    /// A new version of the item.
    NewVersion(Version),
    /// The newest version already has these bytes: nothing was sent.
    Unchanged(Version),
}

/// Whether a file is saved, as the connectors can tell.
#[derive(Debug, PartialEq, Eq)]
pub enum SavedCheck {
    /// Not open with unsaved changes in the program that handles it.
    Saved,
    Unsaved { document: String, connector: String },
    CantTell(String),
}

/// Ask the connector for `file`'s type whether it has the file open with unsaved changes.
///
/// A program may list documents without their files (SolidCraft's tabs carry only a name), so a
/// document with no path matches by name: the file name without its extension. Another open file
/// of the same name can then make a saved file look unsaved.
///
/// The other way round: when no listed document matches but the program's lock file says the
/// file is open (a second window, a tab under another name), the answer is "can't tell", and the
/// user is asked. What stays possible: the file open in two windows of one program on this
/// computer, the listed one saved and the other not.
///
/// This function gathers the [`ProgramView`] from the connector and the lock file. [`judge_saved`]
/// holds the rule.
pub fn saved_check(registry: &mut Registry, file: &Path) -> SavedCheck {
    let Some(c) = registry.for_path(file) else {
        return SavedCheck::CantTell("no connector handles this file type".into());
    };
    let id = c.info().id.clone();
    if let Some(spec) = c.sidecar() {
        return sidecar_saved(&id, &spec, file);
    }
    let lock = c.lock_convention().map(|conv| conv.read(&conv.lock_for(file)));
    let documents = if c.operations().contains(&Operation::OpenDocuments) {
        c.open_documents().map_err(|e| format!("{id}: {e}"))
    } else {
        Err(format!("{id} can't list its open documents now"))
    };
    let lock_live = lock.as_ref().is_some_and(|l| l.is_open(now_secs()));
    let reachable_pid = c.reachable_pid();
    // Other windows can start a program, so they are asked only when the lock is not live.
    let other_windows = if lock_live { None } else { c.other_windows() };
    let view = ProgramView {
        connector: &id,
        lock: lock.as_ref(),
        documents: documents.as_deref().map_err(|e| e.clone()),
        reachable_pid,
        other_windows: other_windows.as_deref(),
    };
    judge_saved(file, &view, now_secs())
}

/// The saved check of a file whose program writes a sidecar: saved when the sidecar names the file's SHA-256.
fn sidecar_saved(id: &str, spec: &SidecarSpec, file: &Path) -> SavedCheck {
    let name = spec.file_name_for(file);
    let sha = match sha256_file(file) {
        Ok((sha, _)) => sha,
        Err(e) => return SavedCheck::CantTell(format!("{}: {e}", file.display())),
    };
    match spec.read(file, &sha) {
        SidecarRead::Matches { .. } => SavedCheck::Saved,
        SidecarRead::Missing => {
            SavedCheck::CantTell(format!("{id}: no sidecar file {name} is beside it, so the agent cannot tell that the export is complete"))
        }
        SidecarRead::Stale => SavedCheck::CantTell(format!("{id}: its sidecar file {name} is for other content, so the export may not be complete")),
        SidecarRead::Unreadable(why) => SavedCheck::CantTell(format!("{id}: its sidecar file {name} does not read ({why})")),
    }
}

/// What the agent knows about one file in its program, for [`judge_saved`].
pub struct ProgramView<'a> {
    /// The connector's id, for the words.
    pub connector: &'a str,
    /// The file's lock now. `None` when the connector has no lock convention.
    pub lock: Option<&'a LockState>,
    /// The documents the program lists, or why they could not be read.
    pub documents: std::result::Result<&'a [OpenDocument], String>,
    /// The process of the program window that the connector reaches, when it can tell.
    pub reachable_pid: Option<u32>,
    /// The program's other windows on this computer, which the connector cannot reach. `None` when it cannot tell.
    pub other_windows: Option<&'a [u32]>,
}

/// The one rule for "is this file saved?", for the check-in and the status alike. `now` is Unix seconds.
///
/// Pure: it reads no file and calls no connector. The caller gathers the [`ProgramView`].
pub fn judge_saved(file: &Path, view: &ProgramView<'_>, now: u64) -> SavedCheck {
    let id = view.connector;
    let stem = file.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    let lock_open = view.lock.is_some_and(|l| l.is_open(now));
    let lock_pid = match view.lock {
        Some(LockState::Held(info)) => info.pid,
        _ => None,
    };
    if let (true, Some(p), Some(q)) = (lock_open, lock_pid, view.reachable_pid)
        && p != q
    {
        return SavedCheck::CantTell(format!("it is open in a {id} window that the agent cannot reach (process {p})"));
    }
    let docs: &[OpenDocument] = match &view.documents {
        Ok(docs) => docs,
        Err(why) => return SavedCheck::CantTell(why.clone()),
    };
    // A document with no path matches by name, and only while the file is open in the program.
    // With a lock convention and no live lock, a tab of the same name is another file.
    let name_may_match = view.lock.is_none() || lock_open;
    let matching: Vec<&OpenDocument> = docs
        .iter()
        .filter(|d| match &d.path {
            Some(p) => same_file(p, file),
            None => name_may_match && d.name.to_lowercase() == stem,
        })
        .collect();
    if let Some(d) = matching.iter().find(|d| d.dirty == Some(true)) {
        return SavedCheck::Unsaved { document: d.name.clone(), connector: id.to_string() };
    }
    if matching.iter().any(|d| d.dirty.is_none()) {
        return SavedCheck::CantTell(format!("{id} has it open but doesn't say whether it is saved"));
    }
    if matching.is_empty() && lock_open {
        return SavedCheck::CantTell(format!("a lock file says it is open, but no document {id} lists matches it"));
    }
    if let (true, Some(list)) = (matching.is_empty(), view.other_windows)
        && !list.is_empty()
    {
        let pids: Vec<String> = list.iter().map(u32::to_string).collect();
        return SavedCheck::CantTell(format!("{id} windows run that the agent cannot reach (process {})", pids.join(", ")));
    }
    SavedCheck::Saved
}

/// One local copy's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub path: ProjectPath,
    pub item: String,
    pub local: LocalState,
    pub checked_out: bool,
    /// The version the local copy started from.
    pub number: u32,
    /// The server's current version; `None` when the server couldn't be asked.
    pub server_number: Option<u32>,
    /// Someone else holds the lease.
    pub leased_by: Option<Holder>,
    /// Design property keys whose design text waits to go to the server.
    pub properties_to_send: Vec<String>,
    /// Design property keys whose server text waits to go into the design.
    pub properties_to_write: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalState {
    Missing,
    Unchanged,
    Changed,
}

/// The local root, its recorded state, and the server.
pub struct Workspace<'s> {
    root: PathBuf,
    server: &'s dyn Server,
    holder: Holder,
    state: State,
    /// The connectors' lock-file conventions: a file a program has open isn't replaced.
    locks: Vec<Arc<dyn LockConvention>>,
    /// Held for as long as this workspace is open: one agent process per local root.
    _guard: std::fs::File,
    /// When this process last renewed its leases ([`Workspace::renew_leases`]).
    last_renewal: Option<std::time::Instant>,
    /// The design stamp key and the connectors' stamp readers and writers ([`crate::stamp`]).
    stamp_key: Option<String>,
    stamps: Vec<Arc<dyn DesignStamp>>,
    /// The sidecar settings of the export types ([`crate::export`]).
    sidecars: Vec<SidecarSpec>,
    /// Problems that did not stop a flow, for the caller to show ([`Workspace::take_warnings`]).
    warnings: Vec<String>,
    /// The design property readers and writers ([`design_props`]). Empty when the step is off.
    design_props: Vec<Arc<dyn DesignProperties>>,
    /// The design link readers ([`design_links`]). Empty when the step is off.
    design_links: Vec<Arc<dyn DesignLinks>>,
}

/// How often a long-running agent (the MCP server) renews its leases. The server's leases last
/// 24 hours by default, so hourly leaves a wide margin.
pub const RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// Who holds the lease of an item, as this computer sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseSeen {
    /// This account on this computer.
    Here,
    /// This account on another computer. The web portal counts as one, with its browser's name.
    SameAccountElsewhere(Holder),
    /// Another account.
    OtherAccount(Holder),
    /// Nobody holds the lease.
    Free,
}

/// What renewing one of this PC's check-outs found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// Still this PC's: the server moved its expiry on.
    Renewed(ProjectPath),
    /// Free on the server, and [`Workspace::may_end_here`] is true: the local file is there, has no
    /// edits, and isn't open in a program. The check-out ended here (undone in the web portal, or
    /// lapsed). The file is read-only at the newest version.
    Ended(ProjectPath),
    /// Free on the server, and the local copy has edits, is open in a program, or is missing: the
    /// lease was taken back here, and the local copy is kept.
    TakenBack(ProjectPath),
    /// Someone else holds the lease. The local copy and its edits are untouched; checking it in
    /// will be refused until they give it back.
    Lost { path: ProjectPath, holder: Holder },
    /// The server couldn't be asked, or refused for another reason.
    Failed { path: ProjectPath, why: String },
}

impl<'s> Workspace<'s> {
    /// The workspace at `root` (made when missing) for `holder`.
    /// Only one process may have a local root open at a time (its state would be overwritten by
    /// the other's); a second one is refused with [`WorkspaceError::Busy`].
    pub fn open(root: &Path, server: &'s dyn Server, holder: Holder) -> Result<Workspace<'s>> {
        let dir = root.join(crate::store::STATE_DIR);
        make_folder(&dir)?;
        let lock_file = dir.join("agent.lock");
        let guard = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_file).map_err(|e| file_error(e, "open", &lock_file))?;
        match guard.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(WorkspaceError::Busy(root.to_path_buf())),
            Err(std::fs::TryLockError::Error(e)) => return Err(file_error(e, "lock", &lock_file).into()),
        }
        let mut state = State::load(root)?;
        // The records' check-outs are their account's leases: another account would see them all
        // as lost, so a root with records is refused to anyone else. An empty one takes the new
        // account.
        match &state.account {
            Some(recorded) if *recorded != holder.user && !state.files.is_empty() => {
                return Err(WorkspaceError::OtherAccount { recorded: recorded.clone(), now: holder.user.clone() });
            }
            _ => state.account = Some(holder.user.clone()),
        }
        Ok(Workspace {
            root: root.to_path_buf(),
            server,
            holder,
            state,
            locks: Vec::new(),
            _guard: guard,
            last_renewal: None,
            stamp_key: None,
            stamps: Vec::new(),
            sidecars: Vec::new(),
            warnings: Vec::new(),
            design_props: Vec::new(),
            design_links: Vec::new(),
        })
    }

    /// Keep this PC's check-outs in step with the server. Leases lapse on the server after a set
    /// time (24 hours by default), so the agent checks each one whenever it runs. Each check-out's
    /// lease is read first:
    /// - Held here: the lease is renewed ([`Renewal::Renewed`]).
    /// - Free, and [`Workspace::may_end_here`] is true: the check-out ends here
    ///   ([`Renewal::Ended`]), as [`Workspace::end_check_out_here`] does.
    /// - Free, and the local copy has edits, is open in a program, or is missing: the lease is
    ///   taken back, and the local copy is kept ([`Renewal::TakenBack`]).
    /// - Held by another account, or by this account on another computer: reported as lost, never
    ///   taken back ([`Renewal::Lost`]).
    ///
    /// Local files are never replaced while they have edits. A server error is reported as
    /// [`Renewal::Failed`].
    pub fn renew_leases(&mut self) -> Vec<Renewal> {
        self.last_renewal = Some(std::time::Instant::now());
        // Collect the records first, then act on each one.
        let records: Vec<(ProjectPath, String)> =
            self.state.files.values().filter(|lf| lf.checked_out).map(|lf| (lf.path.clone(), lf.item.clone())).collect();
        records.into_iter().map(|(path, item)| self.renew_one(path, &item)).collect()
    }

    /// One check-out's renewal, as [`Workspace::renew_leases`] describes.
    fn renew_one(&mut self, path: ProjectPath, item_id: &str) -> Renewal {
        let item = match self.server.item(item_id) {
            Ok(item) => item,
            Err(e) => return Renewal::Failed { path, why: e.to_string() },
        };
        match self.seen_in(&item) {
            LeaseSeen::Here => match self.server.check_out(item_id, &self.holder) {
                Ok(_) => Renewal::Renewed(path),
                Err(ServerError::LeasedByOther(l)) => Renewal::Lost { path, holder: l.holder },
                Err(e) => Renewal::Failed { path, why: e.to_string() },
            },
            LeaseSeen::SameAccountElsewhere(holder) | LeaseSeen::OtherAccount(holder) => Renewal::Lost { path, holder },
            LeaseSeen::Free => match self.may_end_here(&path) {
                Ok(true) => match self.end_check_out_here(&path) {
                    Ok(_) => Renewal::Ended(path),
                    Err(e) => Renewal::Failed { why: e.to_string(), path },
                },
                Ok(false) => match self.check_out(&path) {
                    Ok(_) => Renewal::TakenBack(path),
                    Err(WorkspaceError::Server(ServerError::LeasedByOther(l))) => Renewal::Lost { path, holder: l.holder },
                    Err(e) => Renewal::Failed { why: e.to_string(), path },
                },
                Err(e) => Renewal::Failed { why: e.to_string(), path },
            },
        }
    }

    /// Who holds the lease of the item at `path`, as this computer sees it. One server read.
    pub fn lease_seen(&self, path: &ProjectPath) -> Result<LeaseSeen> {
        let item = self.server.find(path)?.ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        Ok(self.seen_in(&item))
    }

    /// `item`'s lease, as this account on this computer sees it.
    fn seen_in(&self, item: &Item) -> LeaseSeen {
        match &item.lease {
            None => LeaseSeen::Free,
            Some(l) if same_computer(&l.holder, &self.holder) => LeaseSeen::Here,
            Some(l) if l.holder.user.eq_ignore_ascii_case(&self.holder.user) => LeaseSeen::SameAccountElsewhere(l.holder.clone()),
            Some(l) => LeaseSeen::OtherAccount(l.holder.clone()),
        }
    }

    /// Whether the local copy of `path` differs from the version its record started from. No
    /// record, or no local file, means no edits.
    pub fn has_local_edits(&self, path: &ProjectPath) -> Result<bool> {
        let Some(lf) = self.state.get(path) else { return Ok(false) };
        Ok(self.local_sha(path)?.is_some_and(|sha| Self::user_edit(lf, &sha)))
    }

    /// Whether a check-out that the server no longer holds may end here, as
    /// [`Workspace::end_check_out_here`] would end it. True only when the file is checked out
    /// here, the local file exists, it has no local edits, and no program has it open. A missing
    /// file, or one that is open, is false. Reads the program's lock files, as the save does.
    pub fn may_end_here(&self, path: &ProjectPath) -> Result<bool> {
        let checked_out = self.state.get(path).is_some_and(|lf| lf.checked_out);
        Ok(checked_out && self.end_blocker(path)?.is_none())
    }

    /// Why a check-out can't end here, or `None` when it can. The file must exist, have no local
    /// edits, and not be open in a program.
    fn end_blocker(&self, path: &ProjectPath) -> Result<Option<String>> {
        if !self.local_path(path).is_file() {
            return Ok(Some("isn't on this computer".into()));
        }
        if self.has_local_edits(path)? {
            return Ok(Some("has local edits".into()));
        }
        Ok(self.open_by(path).map(|by| format!("is open in a program ({by})")))
    }

    /// End a check-out that the server no longer holds (undone in the web portal, or lapsed). The
    /// record is no longer checked out, the file is read-only, and the newest version is local.
    /// Refused, with nothing changed, unless [`Workspace::may_end_here`] is true: the file isn't
    /// checked out here, isn't on this computer, has local edits, or is open in a program. The
    /// server's release is not called: the lease is gone, or it isn't this PC's.
    pub fn end_check_out_here(&mut self, path: &ProjectPath) -> Result<Version> {
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        if !lf.checked_out {
            return Err(WorkspaceError::LeaseRefused { path: path.clone(), why: "isn't checked out here".into() });
        }
        if let Some(why) = self.end_blocker(path)? {
            return Err(WorkspaceError::LeaseRefused { path: path.clone(), why });
        }
        let local = self.local_path(path);
        // Only the agent's own pull differs from the version: the version goes back first.
        if local.is_file() && self.local_sha(path)?.is_some_and(|sha| sha != lf.sha256) {
            let version = self.server.version_of(&lf.item, &lf.version)?;
            self.download_to(path, &version, false)?;
            self.placed_again(path);
        }
        if local.is_file() {
            set_read_only(&local, true)?;
        }
        let current = self.state.get(path).cloned().unwrap_or_else(|| lf.clone());
        self.state.put(LocalFile { checked_out: false, ..current });
        self.save_state()?;
        self.get_latest(path)
    }

    /// Take over a check-out that this account holds on another computer. The user asks first:
    /// nothing calls this on its own. The server's lease is released by force, then checked out
    /// here, as [`Workspace::check_out`] does. A free or own lease is checked out as usual.
    /// Refused, with nothing changed on the server, when another account holds the lease, or
    /// when the local copy has edits on an older version. When the check-out here fails after the
    /// lease was released, the error says the lease was taken from the other computer and not
    /// checked out here.
    pub fn take_over(&mut self, path: &ProjectPath) -> Result<CheckedOut> {
        let item = self.server.find(path)?.ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        match self.seen_in(&item) {
            LeaseSeen::Free | LeaseSeen::Here => self.check_out(path),
            LeaseSeen::OtherAccount(holder) => Err(WorkspaceError::LeaseRefused {
                path: path.clone(),
                why: format!("is checked out by {holder}. Ask that person to undo the check-out."),
            }),
            LeaseSeen::SameAccountElsewhere(from) => {
                let older = self.has_local_edits(path)? && self.state.get(path).is_some_and(|lf| lf.version != item.current.id);
                if older {
                    return Err(WorkspaceError::LeaseRefused {
                        path: path.clone(),
                        why: "can't be taken over: the local copy has edits on an older version".into(),
                    });
                }
                self.server.release_forced(&item.id, &self.holder)?;
                // The lease is gone from `from` now. If this PC can't take it, say so, so the
                // user knows nobody holds it.
                self.check_out(path).map_err(|e| WorkspaceError::LeaseRefused {
                    path: path.clone(),
                    why: format!("was taken from {from}, but this PC couldn't check it out ({e}). Check it out again."),
                })
            }
        }
    }

    /// [`Workspace::renew_leases`], when it hasn't run in this process for `every` (none ran yet
    /// counts as due).
    pub fn renew_leases_if_due(&mut self, every: std::time::Duration) -> Option<Vec<Renewal>> {
        match self.last_renewal {
            Some(at) if at.elapsed() < every => None,
            _ => Some(self.renew_leases()),
        }
    }

    /// Use these lock-file conventions (from [`Registry::lock_conventions`]) to keep from
    /// replacing a file a program has open.
    pub fn set_lock_conventions(&mut self, locks: Vec<Arc<dyn LockConvention>>) {
        self.locks = locks;
    }

    /// Stamp designs under `key` with these readers and writers (from [`Registry::design_stamps`]):
    /// at add, and compared at check-in. Without a key nothing is stamped or checked.
    pub fn set_design_stamp(&mut self, key: Option<String>, stamps: Vec<Arc<dyn DesignStamp>>) {
        self.stamp_key = key;
        self.stamps = stamps;
    }

    /// Read the sidecar files of these export types (from [`Registry::sidecars`]): for the design record, the design check and the check-in note.
    pub fn set_sidecars(&mut self, sidecars: Vec<SidecarSpec>) {
        self.sidecars = sidecars;
    }

    /// The key and the stamp reader and writer for `path`'s type, when it is stamped.
    fn stamper(&self, path: &ProjectPath) -> Option<(String, Arc<dyn DesignStamp>)> {
        let key = self.stamp_key.clone()?;
        let ext = path.file_name().rsplit_once('.')?.1.to_ascii_lowercase();
        self.stamps.iter().find(|s| s.extensions().contains(&ext)).map(|s| (key, Arc::clone(s)))
    }

    /// Whether files like `path` get the PDM's design stamp.
    pub fn stamps(&self, path: &ProjectPath) -> bool {
        self.stamper(path).is_some()
    }

    /// The problems since the last call that did not stop a flow, such as an item property that
    /// was not written after a check-in. The caller shows them to the user.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// The sidecar settings for `path`'s type.
    fn sidecar_for(&self, path: &ProjectPath) -> Option<&SidecarSpec> {
        let ext = path.file_name().rsplit_once('.')?.1.to_ascii_lowercase();
        self.sidecars.iter().find(|s| s.extensions.contains(&ext))
    }

    /// For an export type whose sidecar names the design: the design that the local sidecar names for content `sha256`.
    /// `None` when the type has no such sidecar. `Some(None)` when no matching sidecar names a design.
    fn sidecar_design(&self, path: &ProjectPath, sha256: &str) -> Option<Option<String>> {
        let spec = self.sidecar_for(path)?;
        spec.design_field.as_ref()?;
        match spec.read(&self.local_path(path), sha256) {
            SidecarRead::Matches { design: Some(id), .. } => Some(Some(id)),
            _ => Some(None),
        }
    }

    /// The stamp in the local copy of `path`, as a record.
    fn design_of_local(&self, path: &ProjectPath) -> DesignRecord {
        if self.sidecar_for(path).is_some_and(|s| s.design_field.is_some()) {
            let Ok((sha, _)) = sha256_file(&self.local_path(path)) else {
                return DesignRecord::Unknown;
            };
            return match self.sidecar_design(path, &sha) {
                Some(Some(id)) => DesignRecord::Stamped(id),
                _ => DesignRecord::Unknown,
            };
        }
        match self.stamper(path) {
            Some((key, stamp)) => match std::fs::read(self.local_path(path)) {
                Ok(bytes) => stamp.read(&bytes, &key).into(),
                Err(_) => DesignRecord::Unknown,
            },
            None => DesignRecord::Unknown,
        }
    }

    /// Write `id` into the local design and check it reads back.
    fn stamp_local(&self, path: &ProjectPath, key: &str, stamp: &Arc<dyn DesignStamp>, id: &str) -> Result<()> {
        self.ensure_not_open(path)?;
        let local = self.local_path(path);
        let err = |why: String| WorkspaceError::Stamp { path: path.clone(), why };
        stamp.write(&local, key, id).map_err(err)?;
        match stamp.read(&read_file(&local)?, key) {
            StampRead::Stamped(s) if s == id => Ok(()),
            other => Err(err(format!("it didn't read back after writing ({other:?})"))),
        }
    }

    /// The first check-out of a design with no part number writes the item's part number into it,
    /// with the rule of the add. Never fails: each problem goes into `note`.
    fn number_at_check_out(&mut self, path: &ProjectPath, note: &mut PropertyNote) {
        let Some(p) = self.props_for(path) else { return };
        let Some(lf) = self.state.get(path).cloned() else { return };
        if !lf.checked_out {
            return;
        }
        // The user's edit is never written over. The agent's own pull is not an edit.
        match self.local_sha(path) {
            Ok(Some(sha)) if !Self::user_edit(&lf, &sha) => {}
            _ => return,
        }
        let local = self.local_path(path);
        let Ok(bytes) = std::fs::read(&local) else { return };
        let Ok(design) = p.read(&bytes) else { return };
        if !design.get(PART_NUMBER).is_empty() || design.part_number_expression {
            return;
        }
        let Ok(fields) = self.server.item_fields(&lf.item) else { return };
        let Some(number) = fields.part_number.filter(|n| !n.is_empty()) else { return };
        if let Some(by) = self.open_by(path) {
            note.notes.push(format!(
                "The design is open ({by}), so the agent did not write the item's part number {number} into it. The agent writes it at the next check-out."
            ));
            return;
        }
        let values = BTreeMap::from([(PART_NUMBER.to_string(), number.clone())]);
        let written = p.write(&local, &values, None).and_then(|()| {
            let bytes = std::fs::read(&local).map_err(|e| e.to_string())?;
            if p.read(&bytes)?.get(PART_NUMBER) == number.as_str() {
                Ok(())
            } else {
                Err("the part number did not read back after the write".to_string())
            }
        });
        let result = written.and_then(|()| std::fs::read(&local).map(|b| sha256_bytes(&b)).map_err(|e| e.to_string()));
        match result {
            Ok(new_sha) => {
                if let Some(mut lf) = self.state.get(path).cloned() {
                    lf.properties.pulled_sha = Some(new_sha);
                    self.state.put(lf);
                }
                note.notes.push(format!("The design had no part number. The agent wrote the item's part number {number} into it at this check-out."));
            }
            Err(why) => {
                let changed = !matches!(self.local_sha(path), Ok(Some(sha)) if !Self::user_edit(&lf, &sha));
                if changed {
                    let restored = match self.server.version_of(&lf.item, &lf.version) {
                        Ok(version) => self.download_to(path, &version, false),
                        Err(e) => Err(e.into()),
                    };
                    match restored {
                        Ok(()) => self.placed_again(path),
                        Err(r) => note.notes.push(format!("The agent could not put the version back: {r}.")),
                    }
                }
                note.notes.push(format!("The agent could not write the item's part number {number} into the design: {why}. The check-out is done without it."));
            }
        }
    }

    /// The first check-out of an item with no PDM stamp writes one into the local file, so that a
    /// check-in of another design over it is refused. Never fails: each problem goes into `note`.
    fn stamp_at_check_out(&mut self, path: &ProjectPath, note: &mut PropertyNote) {
        let Some((key, stamp)) = self.stamper(path) else { return };
        if self.sidecar_for(path).is_some_and(|s| s.design_field.is_some()) {
            return;
        }
        let Some(lf) = self.state.get(path).cloned() else { return };
        if !lf.checked_out || lf.design != DesignRecord::Unstamped {
            return;
        }
        // The user's edit is never stamped over. The agent's own pull is not an edit.
        match self.local_sha(path) {
            Ok(Some(sha)) if !Self::user_edit(&lf, &sha) => {}
            _ => return,
        }
        if let Some(by) = self.open_by(path) {
            note.notes.push(format!(
                "The design is open ({by}), so the agent did not write its PDM stamp. The agent writes it at the next check-out."
            ));
            return;
        }
        let id = crate::stamp::new_design_id();
        let written = match self.stamp_local(path, &key, &stamp, &id) {
            Ok(()) => std::fs::read(self.local_path(path)).map(|b| sha256_bytes(&b)).map_err(WorkspaceError::from),
            Err(e) => Err(e),
        };
        match written {
            Ok(new_sha) => {
                let mut lf = lf;
                lf.design = DesignRecord::Stamped(id);
                lf.properties.pulled_sha = Some(new_sha);
                self.state.put(lf);
                note.notes.push(
                    "The design had no PDM stamp. The agent wrote one at this check-out, so a check-in of another design over this file is refused.".into(),
                );
            }
            Err(e) => {
                // The user's edits were left alone before the writes, so any other bytes are this
                // check-out's own writes, such as the part number, and they go back with the version.
                let changed = !matches!(self.local_sha(path), Ok(Some(sha)) if sha == lf.sha256);
                if changed {
                    let restored = match self.server.version_of(&lf.item, &lf.version) {
                        Ok(version) => self.download_to(path, &version, false),
                        Err(e) => Err(e.into()),
                    };
                    match restored {
                        Ok(()) => {
                            self.placed_again(path);
                            note.notes.push(
                                "The agent put the checked-out version back, so the design has neither the stamp nor the part number of this check-out.".into(),
                            );
                        }
                        Err(r) => note.notes.push(format!("The agent could not put the version back: {r}.")),
                    }
                }
                note.notes.push(format!("The agent could not write the PDM stamp: {e}. The check-out is done without it."));
            }
        }
    }

    /// After the agent put a version's bytes back, the record's design is the design of the local copy.
    fn design_after_undo(&mut self, path: &ProjectPath) {
        if self.stamper(path).is_none() || self.sidecar_for(path).is_some_and(|s| s.design_field.is_some()) {
            return;
        }
        let design = self.design_of_local(path);
        if let Some(mut lf) = self.state.get(path).cloned() {
            lf.design = design;
            self.state.put(lf);
        }
    }

    /// Refuse a check-in of a file that isn't the design its base version is: stamped as another
    /// design, or with no stamp when the base had one, or with a stamp that doesn't read.
    fn check_design(&self, path: &ProjectPath, lf: &LocalFile, bytes: &[u8]) -> Result<()> {
        if let Some(now) = self.sidecar_design(path, &sha256_bytes(bytes)) {
            return self.check_export_design(path, lf, now);
        }
        let Some((key, stamp)) = self.stamper(path) else { return Ok(()) };
        let base = match &lf.design {
            // Recorded before stamps were read: read the base version itself.
            DesignRecord::Unknown => DesignRecord::from(stamp.read(&self.server.download(&lf.version)?, &key)),
            known => known.clone(),
        };
        let other = |id: &str| {
            self.state
                .files
                .values()
                .find(|f| f.path.key() != path.key() && f.design == DesignRecord::Stamped(id.to_string()))
                .map(|f| format!("it is stamped as the design of {}", f.path))
                .unwrap_or_else(|| "it is stamped as another design".into())
        };
        let refuse = |why: String| Err(WorkspaceError::OtherDesign { path: path.clone(), why });
        match (base, stamp.read(bytes, &key)) {
            (_, StampRead::Unreadable(why)) => Err(WorkspaceError::Stamp { path: path.clone(), why: format!("it doesn't read ({why}), so the file can't be checked") }),
            (DesignRecord::Stamped(a), StampRead::Stamped(b)) if a == b => Ok(()),
            (DesignRecord::Stamped(_) | DesignRecord::Unstamped, StampRead::Stamped(b)) => refuse(other(&b)),
            (DesignRecord::Stamped(_), StampRead::NotStamped) => refuse("it has no PDM stamp, and the version it started from had one".into()),
            // Added before stamps: nothing to compare with.
            (DesignRecord::Unstamped, StampRead::NotStamped) => Ok(()),
            (DesignRecord::Unknown, _) => Err(WorkspaceError::Stamp {
                path: path.clone(),
                why: format!("the version it started from (v{}) doesn't read, so the file can't be checked", lf.number),
            }),
        }
    }

    /// The design check of an export file: the design its sidecar names against the version it started from.
    /// Two sources name the base's design: the item property (written at each new version) and this
    /// computer's record. The check passes when either names the sidecar's design. With neither, nothing is compared.
    fn check_export_design(&self, path: &ProjectPath, lf: &LocalFile, now: Option<String>) -> Result<()> {
        let refuse = |why: String| -> Result<()> { Err(WorkspaceError::OtherDesign { path: path.clone(), why }) };
        let mut known = Vec::new();
        if let DesignRecord::Stamped(a) = &lf.design {
            known.push(a.clone());
        }
        known.extend(self.item_design(path, &lf.item));
        if known.is_empty() {
            return Ok(());
        }
        match now {
            Some(b) if known.contains(&b) => Ok(()),
            Some(b) => {
                let other = self
                    .state
                    .files
                    .values()
                    .find(|f| f.path.key() != path.key() && f.design == DesignRecord::Stamped(b.clone()))
                    .map(|f| format!("its sidecar names the design of {}", f.path));
                refuse(other.unwrap_or_else(|| format!("its sidecar names another design ({b})")))
            }
            None => refuse("no sidecar file names its design, and the version it started from had one".into()),
        }
    }

    /// The design that the item's property names, for an export type whose sidecar names one.
    /// `None` when the property is not there or does not read.
    fn item_design(&self, path: &ProjectPath, item: &str) -> Option<String> {
        let field = self.sidecar_for(path)?.design_field.clone()?;
        let properties = self.server.properties(item).ok()?;
        property_text(properties.get(&property_key(&field))?)
    }

    /// Keep the sidecar's design and version as properties of `item`, after a new version made of
    /// `bytes`. The version is already in the PDM, so a property that is not written is a warning.
    fn write_export_properties(&mut self, path: &ProjectPath, item: &str, number: u32, bytes: &[u8]) {
        let Some(spec) = self.sidecar_for(path).cloned() else { return };
        let SidecarRead::Matches { design, version } = spec.read(&self.local_path(path), &sha256_bytes(bytes)) else { return };
        for (field, value) in [(spec.design_field, design), (spec.version_field, version)] {
            let (Some(field), Some(value)) = (field, value) else { continue };
            let key = property_key(&field);
            if let Err(e) = self.server.set_property(item, &key, &property_value(&value)) {
                self.warnings.push(format!("{path} is version {number} in the PDM, but its item property {key} was not written: {e}"));
            }
        }
    }

    /// The check-in note for an export file: the program's version of the design, from a sidecar that matches `bytes`.
    fn export_note(&self, path: &ProjectPath, bytes: &[u8]) -> Option<String> {
        let spec = self.sidecar_for(path)?;
        let field = spec.version_field.clone()?;
        let local = self.local_path(path);
        match spec.read(&local, &sha256_bytes(bytes)) {
            SidecarRead::Matches { version: Some(v), .. } => Some(format!("{field}: {v}, from the sidecar file {}", spec.file_name_for(&local))),
            _ => None,
        }
    }

    /// For `checkin --other-design`: take the local file as the next version of `path`'s design
    /// even though its stamp differs, by writing the item's design id into it (a new one when the
    /// item had none). A person's explicit choice, so never offered to MCP clients.
    pub fn restamp_as_this_design(&mut self, path: &ProjectPath) -> Result<()> {
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        if !lf.checked_out {
            return Err(WorkspaceError::NotCheckedOut(path.clone()));
        }
        if self.sidecar_for(path).is_some_and(|s| s.design_field.is_some()) {
            let design = self.design_of_local(path);
            self.state.put(LocalFile { design, ..lf });
            return self.save_state();
        }
        let Some((key, stamp)) = self.stamper(path) else { return Ok(()) };
        let base = match &lf.design {
            DesignRecord::Unknown => DesignRecord::from(stamp.read(&self.server.download(&lf.version)?, &key)),
            known => known.clone(),
        };
        let id = match base {
            DesignRecord::Stamped(id) => id,
            _ => crate::stamp::new_design_id(),
        };
        self.stamp_local(path, &key, &stamp, &id)?;
        self.state.put(LocalFile { design: DesignRecord::Stamped(id), ..lf });
        self.save_state()
    }

    /// Refuse when a program's lock file says the file is open.
    fn ensure_not_open(&self, path: &ProjectPath) -> Result<()> {
        match self.open_by(path) {
            Some(by) => Err(WorkspaceError::OpenInProgram { path: path.clone(), by }),
            None => Ok(()),
        }
    }

    /// Who has the file at `path` open, as a program's lock file says. `None` when no lock says
    /// it is open.
    fn open_by(&self, path: &ProjectPath) -> Option<String> {
        let local = self.local_path(path);
        let now = now_secs();
        for conv in &self.locks {
            let state = conv.read(&conv.lock_for(&local));
            if state.is_open(now) {
                return Some(match state {
                    LockState::Held(i) => format!("by {} on {}, {}", i.user, i.host, i.app),
                    _ => "a lock file that doesn't read".into(),
                });
            }
        }
        None
    }

    /// A local file at `path` that the agent has no record of: `Ok(true)` when it is exactly
    /// `version` (it can be adopted), an error when it holds anything else, `Ok(false)` when
    /// there is no file.
    fn check_untracked(&self, path: &ProjectPath, version: &Version) -> Result<bool> {
        match self.local_sha(path)? {
            None => Ok(false),
            Some(sha) if sha == version.sha256 => Ok(true),
            Some(_) => Err(WorkspaceError::Untracked(path.clone())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    pub fn server(&self) -> &'s dyn Server {
        self.server
    }

    pub fn local_path(&self, path: &ProjectPath) -> PathBuf {
        path.to_local(&self.root)
    }

    /// The project path of a local file (any spelling), or of a project path given as text.
    pub fn resolve(&self, file_or_project_path: &Path) -> Result<ProjectPath> {
        if file_or_project_path.is_absolute() || file_or_project_path.has_root() {
            return ProjectPath::from_local(&self.root, file_or_project_path)
                .ok_or_else(|| WorkspaceError::NotUnderRoot(file_or_project_path.to_path_buf()));
        }
        ProjectPath::new(&file_or_project_path.to_string_lossy()).map_err(WorkspaceError::Io)
    }

    fn local_sha(&self, path: &ProjectPath) -> Result<Option<String>> {
        let local = self.local_path(path);
        if !local.is_file() {
            return Ok(None);
        }
        Ok(Some(sha256_file(&local).map_err(|e| file_error(e, "read", &local))?.0))
    }

    fn save_state(&self) -> Result<()> {
        Ok(self.state.save(&self.root)?)
    }

    /// Record the local copy of `path` as `version` (the file is that version now), with the
    /// design stamp it carries.
    fn record(&mut self, path: &ProjectPath, version: &Version, checked_out: bool) {
        let bytes = std::fs::read(self.local_path(path)).ok();
        let mut design = self.design_of_local(path);
        // An export's sidecar names only the content this computer exported. After a download, the
        // sidecar does not match, so the item keeps the design that its record knew.
        if design == DesignRecord::Unknown
            && self.sidecar_for(path).is_some_and(|s| s.design_field.is_some())
            && let Some(old) = self.state.get(path).filter(|lf| lf.item == version.item)
        {
            design = old.design.clone();
        }
        let properties = self.recorded_properties(path, bytes.as_deref());
        self.state.put(LocalFile {
            path: path.clone(),
            item: version.item.clone(),
            version: version.id.clone(),
            number: version.number,
            sha256: version.sha256.clone(),
            checked_out,
            design,
            properties,
        });
    }

    /// Put a local file under the PDM as a new item, version 1. It becomes read-only.
    pub fn add(&mut self, path: &ProjectPath) -> Result<Item> {
        self.add_with_note(path).map(|(item, _)| item)
    }

    /// [`Workspace::add`], with what the design property step did.
    pub fn add_with_note(&mut self, path: &ProjectPath) -> Result<(Item, PropertyNote)> {
        self.add_noting(path).map(|added| (added.item, added.properties))
    }

    /// [`Workspace::add`], with what the design property and reference steps did. The files the
    /// design links are added first, and the new version links them.
    pub fn add_noting(&mut self, path: &ProjectPath) -> Result<Added> {
        self.add_inner(path, &mut BTreeSet::new(), AddMode::default())
    }

    /// [`Workspace::add_noting`] with `mode`. With `design_writes` false, nothing is written into
    /// the design.
    pub fn add_with(&mut self, path: &ProjectPath, mode: AddMode) -> Result<Added> {
        self.add_inner(path, &mut BTreeSet::new(), mode)
    }

    /// Refuses a path that is a link. A link would make a second item for the real file.
    fn refuse_link(&self, path: &ProjectPath) -> Result<()> {
        let real = match real_path(&self.root, path) {
            RealPath::Same => return Ok(()),
            RealPath::Under(p) => p.as_str().to_string(),
            RealPath::Outside(real) => shown_path(&real),
            RealPath::Unknown(why) => format!("a file that the agent cannot find ({why})"),
        };
        Err(WorkspaceError::Linked { path: path.clone(), real })
    }

    /// The add of [`Workspace::add_noting`]. `adding` holds the files that the add of a file
    /// further up is adding (a link cycle is cut there). Nothing of this file stays in `adding`.
    pub(super) fn add_inner(&mut self, path: &ProjectPath, adding: &mut BTreeSet<String>, mode: AddMode) -> Result<Added> {
        if self.state.get(path).is_some() {
            return Err(WorkspaceError::AlreadyInPdm(path.clone()));
        }
        if let Some(refused) = path_refusal(path, self.server.path_check(path)?) {
            return Err(refused);
        }
        if self.server.find(path)?.is_some() {
            return Err(WorkspaceError::AlreadyInPdm(path.clone()));
        }
        let local = self.local_path(path);
        if !local.is_file() {
            return Err(WorkspaceError::Missing(path.clone()));
        }
        self.refuse_link(path)?;
        let bytes = read_file(&local)?;
        self.refuse_before_change(path, &bytes)?;
        let link_plan = self.plan_ready(path, &bytes, adding)?;
        adding.insert(path.key());
        let mut references = ReferenceNote::default();
        let uses = self.add_linked(link_plan, adding, &mut references, mode);
        let outcome = self.add_upload(path, &uses, mode);
        adding.remove(&path.key());
        match outcome {
            Ok((item, properties)) => {
                references.sent = item.current.links.len();
                Ok(Added { item, properties, references })
            }
            Err(e) => Err(after_adding(path, &references, e)),
        }
    }

    /// The checks that refuse an add before anything on this computer changes: empty bytes and a
    /// file open in its program. They write nothing.
    fn refuse_before_change(&self, path: &ProjectPath, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Err(WorkspaceError::Empty(path.clone()));
        }
        self.ensure_not_open(path)
    }

    /// The upload of an add, after its linked files are in the PDM: the design property path, or
    /// the plain one. A design is stamped first, so version 1 carries the stamp.
    fn add_upload(&mut self, path: &ProjectPath, uses: &Uses, mode: AddMode) -> Result<(Item, PropertyNote)> {
        let mut note = PropertyNote::default();
        if let Some(p) = self.props_for(path) {
            // A design whose properties don't read is added as before, without them.
            let bytes = read_file(&self.local_path(path))?;
            match p.read(&bytes) {
                Ok(_) => return self.add_copying(path, p, uses, mode),
                Err(why) => note.notes.push(format!("The design properties don't read ({why}). The design was added without them.")),
            }
        }
        // A new item is a new design: a new stamp, replacing any a Save As copied in. Written
        // before the upload, so version 1 carries it.
        if let Some((key, stamp)) = self.stamper(path).filter(|_| mode.design_writes) {
            self.stamp_local(path, &key, &stamp, &crate::stamp::new_design_id())?;
        }
        let local = self.local_path(path);
        let bytes = read_file(&local)?;
        let uses = &Uses { own_bodies: self.own_bodies_of(path, &bytes), ..uses.clone() };
        let item = self.server.add_numbered(path, &self.holder, uses, &ItemFields::default(), &mut |_: &str| Ok::<Vec<u8>, String>(bytes.clone()))?;
        self.record(path, &item.current, false);
        self.write_export_properties(path, &item.id, item.current.number, &bytes);
        let mark = set_read_only(&local, true);
        self.save_state()?;
        if let Err(e) = mark {
            return Err(WorkspaceError::Io(format!("{path} is in the PDM as version {}, but {e}", item.current.number)));
        }
        Ok((item, note))
    }

    /// Put a file that the agent makes (a part of a model split) into the PDM at `path`, with
    /// `links`, and keep it here read-only.
    ///
    /// - Not in the PDM: refused when a local file is at `path`. Else the bytes are written, added
    ///   as version 1 with the links, and recorded. A failed add removes the written file.
    /// - In the PDM with the same SHA-256 as its newest version: nothing is sent. The local copy
    ///   is brought to that version when it is missing or older.
    /// - In the PDM with other bytes: checked out, checked in with the links (no lease kept), and
    ///   the local copy becomes the new version. A failed check-in gives the lease back.
    ///
    /// Refused, with nothing sent, when the file is checked out here, when it was changed here
    /// without a check-out, or when a local file is there with no record and other bytes than the
    /// newest version.
    pub fn put_generated(&mut self, path: &ProjectPath, bytes: &[u8], links: &[Link]) -> Result<Generated> {
        let local = self.local_path(path);
        let Some(item) = self.server.find(path)? else {
            if self.local_sha(path)?.is_some() {
                return Err(WorkspaceError::Untracked(path.clone()));
            }
            replace_file(&local, bytes, false)?;
            // The design's description and part number go into the create call, when they are free.
            let mut fields = ItemFields::default();
            if let Some(d) = self.props_for(path).and_then(|p| p.read(bytes).ok()) {
                let description = d.get(DESCRIPTION);
                if !description.is_empty() {
                    fields.description = Some(description.to_string());
                }
                let number = d.get(PART_NUMBER);
                if !number.is_empty() && !matches!(self.server.part_number_taken(number), Ok(true)) {
                    fields.part_number = Some(number.to_string());
                }
            }
            let mut added = self.server.add_numbered(path, &self.holder, &Uses::links(links), &fields, &mut |_: &str| Ok::<Vec<u8>, String>(bytes.to_vec()));
            if let Some(number) = fields.part_number.clone() {
                let exists = matches!(&added, Err(ServerError::Exists(_)));
                if added.is_err() && !exists && matches!(self.server.part_number_taken(&number), Ok(true)) {
                    fields.part_number = None;
                    added = self.server.add_numbered(path, &self.holder, &Uses::links(links), &fields, &mut |_: &str| Ok::<Vec<u8>, String>(bytes.to_vec()));
                }
            }
            return match added {
                Ok(item) => {
                    self.record(path, &item.current, false);
                    set_read_only(&local, true)?;
                    self.after_add(path, item.current.number, true);
                    self.save_state()?;
                    Ok(Generated::Added(item))
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&local);
                    Err(e.into())
                }
            };
        };

        let lf = self.state.get(path).cloned();
        if lf.as_ref().is_some_and(|lf| lf.checked_out) {
            return Err(WorkspaceError::CheckedOut(path.clone()));
        }
        let local_sha = self.local_sha(path)?;
        match &lf {
            Some(lf) if local_sha.as_deref().is_some_and(|sha| sha != lf.sha256) => {
                return Err(WorkspaceError::ChangedWithoutCheckOut(path.clone()));
            }
            None => {
                self.check_untracked(path, &item.current)?;
            }
            Some(_) => {}
        }

        if item.current.sha256 == sha256_bytes(bytes) {
            if local_sha.as_deref() == Some(item.current.sha256.as_str()) {
                set_read_only(&local, true)?;
            } else {
                self.download_to(path, &item.current, true)?;
            }
            // The links point back at the source (the design): they are not fetched here.
            self.record(path, &item.current, false);
            self.save_state()?;
            return Ok(Generated::Unchanged(item.current));
        }

        if local.exists() {
            self.ensure_not_open(path)?;
        }
        // A generated part only sends its values: the agent never writes into its bytes.
        let plan = self.plan_check_in(path, bytes, true, &mut |_, _| None)?;
        self.server.check_out(&item.id, &self.holder)?;
        let version = match self.server.check_in(&item.id, &item.current.id, bytes, &self.holder, links, false) {
            Ok(version) => version,
            Err(e) => {
                let _ = self.server.release(&item.id, &self.holder);
                return Err(e.into());
            }
        };
        replace_file(&local, bytes, true)?;
        self.record(path, &version, false);
        self.finish_check_in(path, plan, version.number);
        self.save_state()?;
        Ok(Generated::NewVersion(version))
    }

    /// Bring the local copy to the current version, read-only, with its linked files.
    pub fn get_latest(&mut self, path: &ProjectPath) -> Result<Version> {
        let item = self.server.find(path)?.ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        match self.state.get(path).cloned() {
            Some(lf) => {
                if lf.checked_out {
                    return Err(WorkspaceError::CheckedOut(path.clone()));
                }
                if self.local_sha(path)?.is_some_and(|sha| Self::user_edit(&lf, &sha)) {
                    return Err(WorkspaceError::ChangedWithoutCheckOut(path.clone()));
                }
            }
            // No record (a new computer, or the record was lost): a file already there is adopted
            // when it is this version, and never replaced when it isn't.
            None => {
                self.check_untracked(path, &item.current)?;
            }
        }
        if self.local_sha(path)?.as_deref() == Some(item.current.sha256.as_str()) {
            set_read_only(&self.local_path(path), true)?;
        } else {
            self.download_to(path, &item.current, true)?;
        }
        self.record(path, &item.current, false);
        self.after_get_latest(path);
        self.fetch_links(&item.current, &mut BTreeSet::new())?;
        self.save_state()?;
        Ok(item.current)
    }

    /// Take the lease and make the local copy writable at the current version.
    pub fn check_out(&mut self, path: &ProjectPath) -> Result<CheckedOut> {
        let item = self.server.find(path)?.ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        // The agent's own pull is not a change of the user's: the version goes back, and the pull
        // runs again below. This stops a false `kept_changes_from`. When the version can't go
        // back (the design is open), the file stays as it is and counts as kept changes.
        let local_now = self.local_sha(path)?;
        let version_back = match (self.state.get(path), local_now.as_deref()) {
            (Some(lf), Some(sha)) if lf.properties.pulled_sha.as_deref() == Some(sha) && sha != lf.sha256 => Some(lf.clone()),
            _ => None,
        };
        if let Some(lf) = version_back
            && let Ok(version) = self.server.version_of(&lf.item, &lf.version)
            && self.download_to(path, &version, !lf.checked_out).is_ok()
        {
            self.placed_again(path);
            self.design_after_undo(path);
        }
        let existing = self.state.get(path).cloned();
        let local_sha = self.local_sha(path)?;
        let changed = matches!((&existing, &local_sha), (Some(lf), Some(sha)) if *sha != lf.sha256);
        if let Some(lf) = &existing
            && !lf.checked_out
            && local_sha.as_deref().is_some_and(|sha| Self::user_edit(lf, sha))
        {
            return Err(WorkspaceError::ChangedWithoutCheckOut(path.clone()));
        }
        // No record: adopt a file that is exactly the current version; refuse anything else
        // before the lease is taken.
        let adopt = existing.is_none() && self.check_untracked(path, &item.current)?;
        self.server.check_out(&item.id, &self.holder)?;

        let local = self.local_path(path);
        // A step on the local file that fails gives back only a lease that this call took. A file that
        // was checked out before keeps its lease: the record still has the check-out, and the file can
        // hold changes that are not checked in.
        let had_lease = existing.as_ref().is_some_and(|lf| lf.checked_out);
        let give_back = || {
            if !had_lease {
                let _ = self.server.release(&item.id, &self.holder);
            }
        };
        let make_writable = || set_read_only(&local, false).inspect_err(|_| give_back());
        let mut kept_changes_from = None;
        match &existing {
            // Changes on an older version stay; check-in will say the base is stale.
            Some(lf) if changed => {
                if lf.version != item.current.id {
                    kept_changes_from = Some(lf.number);
                }
                make_writable()?;
                self.state.put(LocalFile { checked_out: true, ..lf.clone() });
            }
            Some(lf) if local_sha.is_some() && lf.version == item.current.id => {
                make_writable()?;
                self.record(path, &item.current, true);
            }
            None if adopt => {
                make_writable()?;
                self.record(path, &item.current, true);
            }
            _ => {
                if let Err(e) = self.download_to(path, &item.current, false) {
                    give_back();
                    return Err(e);
                }
                self.record(path, &item.current, true);
            }
        }
        let mut properties = self.after_check_out(path, had_lease);
        self.number_at_check_out(path, &mut properties);
        self.stamp_at_check_out(path, &mut properties);
        self.save_state()?;
        self.fetch_links(&item.current, &mut BTreeSet::new())?;
        self.save_state()?;
        Ok(CheckedOut { path: local, number: item.current.number, kept_changes_from, properties })
    }

    /// Upload the local file as a new version and make it read-only again (unless `keep`).
    /// `confirm_saved` is asked only when no connector can tell whether the file is saved; it
    /// gets the file and the reason, and answers whether the user confirms it is saved.
    /// A design property that changed on both sides stops the check-in with
    /// [`WorkspaceError::PropertyConflict`]: this short form never chooses for the user (see
    /// [`Workspace::check_in_choosing`]).
    pub fn check_in(
        &mut self,
        path: &ProjectPath,
        registry: &mut Registry,
        confirm_saved: &mut dyn FnMut(&Path, &str) -> bool,
        keep: bool,
    ) -> Result<CheckIn> {
        self.check_in_choosing(path, registry, confirm_saved, keep, &mut |_, _| None).map(|c| c.result)
    }

    /// [`Workspace::check_in`], where `choose` settles design properties that changed on both
    /// sides (`None`, or a map that leaves a key out, stops the check-in, and nothing changes).
    pub fn check_in_choosing(
        &mut self,
        path: &ProjectPath,
        registry: &mut Registry,
        confirm_saved: &mut dyn FnMut(&Path, &str) -> bool,
        keep: bool,
        choose: &mut Chooser<'_>,
    ) -> Result<CheckedIn> {
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        if !lf.checked_out {
            return Err(WorkspaceError::NotCheckedOut(path.clone()));
        }
        let local = self.local_path(path);
        if !local.is_file() {
            return Err(WorkspaceError::Missing(path.clone()));
        }
        match saved_check(registry, &local) {
            SavedCheck::Saved => {}
            SavedCheck::Unsaved { document, connector } => return Err(WorkspaceError::Unsaved { path: path.clone(), document, connector }),
            SavedCheck::CantTell(why) => {
                if !confirm_saved(&local, &why) {
                    return Err(WorkspaceError::NotConfirmedSaved { path: path.clone(), why });
                }
            }
        }
        let mut bytes = read_file(&local)?;
        // Another design copied over the file is refused before the agent asks about its
        // properties or writes into it. A changed file's links are read and checked here too,
        // before any question or write.
        let mut link_plan: Option<LinkPlan> = None;
        if sha256_bytes(&bytes) != lf.sha256 {
            self.check_design(path, &lf, &bytes)?;
            link_plan = Some(self.plan_ready(path, &bytes, &BTreeSet::new())?);
        }
        let plan = self.plan_check_in(path, &bytes, false, choose)?;
        if let Some(written) = &plan.bytes {
            bytes = written.clone();
        }
        // The plan can change the record, so it is read again.
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        if sha256_bytes(&bytes) == lf.sha256 {
            let mut mark: std::io::Result<()> = Ok(());
            if !keep {
                self.server.release(&lf.item, &self.holder)?;
                mark = set_read_only(&local, true);
            }
            let number = lf.number;
            self.state.put(LocalFile { checked_out: keep, ..lf });
            let properties = self.finish_check_in(path, plan, number);
            self.save_state()?;
            if let Err(e) = mark {
                return Err(WorkspaceError::Io(format!("the check-out of {path} is given back, but {e}")));
            }
            return Ok(CheckedIn { result: CheckIn::Unchanged, properties, references: ReferenceNote::default() });
        }
        self.check_design(path, &lf, &bytes)?;
        // The property step alone changed the file: its links are read now, from the final bytes.
        let link_plan = match link_plan {
            Some(found) => found,
            None => self.plan_ready(path, &bytes, &BTreeSet::new())?,
        };
        let mut references = ReferenceNote::default();
        let mut adding = BTreeSet::from([path.key()]);
        let uses = self.add_linked(link_plan, &mut adding, &mut references, AddMode::default());
        match self.upload_check_in(path, &lf, &bytes, &uses, keep, plan, &mut references) {
            Ok((version, properties)) => Ok(CheckedIn { result: CheckIn::NewVersion(version), properties, references }),
            Err(e) => Err(after_adding(path, &references, e)),
        }
    }

    /// The upload of a check-in and its record, after the linked files are in the PDM. A server
    /// that refuses the references makes no version, and the error is returned.
    #[allow(clippy::too_many_arguments)]
    fn upload_check_in(
        &mut self,
        path: &ProjectPath,
        lf: &LocalFile,
        bytes: &[u8],
        uses: &Uses,
        keep: bool,
        plan: design_props::CheckInPlan,
        references: &mut ReferenceNote,
    ) -> Result<(Version, PropertyNote)> {
        let note = self.export_note(path, bytes);
        let uses = &Uses { own_bodies: self.own_bodies_of(path, bytes), ..uses.clone() };
        let version = self.server.check_in_using(&lf.item, &lf.version, bytes, &self.holder, uses, keep, note.as_deref())?;
        references.sent = version.links.len();
        self.record(path, &version, keep);
        self.write_export_properties(path, &lf.item, version.number, bytes);
        let mut mark: std::io::Result<()> = Ok(());
        if !keep {
            mark = set_read_only(&self.local_path(path), true);
        }
        let properties = self.finish_check_in(path, plan, version.number);
        self.save_state()?;
        if let Err(e) = mark {
            return Err(WorkspaceError::Io(format!("{path} is checked in as version {}, but {e}", version.number)));
        }
        Ok((version, properties))
    }

    /// Give the lease back. Local changes are an error unless `discard`, which puts the version
    /// back. A discard first moves the changed file to `.pdm-agent/recovered/`, and returns where
    /// it went (`None` when no changed file was there).
    pub fn undo_check_out(&mut self, path: &ProjectPath, discard: bool) -> Result<Option<PathBuf>> {
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        if !lf.checked_out {
            return Err(WorkspaceError::NotCheckedOut(path.clone()));
        }
        let kept = match self.local_sha(path)? {
            Some(sha) if sha == lf.sha256 => {
                set_read_only(&self.local_path(path), true)?;
                None
            }
            // Only the agent's own pull changed it: the version goes back, with no recovered copy.
            Some(sha) if lf.properties.pulled_sha.as_deref() == Some(sha.as_str()) => {
                let version = self.server.version_of(&lf.item, &lf.version)?;
                self.download_to(path, &version, true)?;
                self.placed_again(path);
                self.design_after_undo(path);
                None
            }
            Some(_) if !discard => return Err(WorkspaceError::LocalChanges(path.clone())),
            Some(_) => {
                self.ensure_not_open(path)?;
                let version = self.server.version_of(&lf.item, &lf.version)?;
                let bytes = self.fetch_checked(&version)?;
                let keep_to = recovered_path(&self.root, &crate::lock::utc_now().replace(':', ""), path);
                if let Err(e) = replace_file_keeping_old(&self.local_path(path), &bytes, true, &keep_to) {
                    // A file at keep_to after any error but AlreadyExists is the user's file, moved aside.
                    // AlreadyExists means an earlier copy is there and the user's file was not touched.
                    if e.kind() != std::io::ErrorKind::AlreadyExists && keep_to.try_exists().unwrap_or(true) {
                        return Err(WorkspaceError::KeptCopy { kept: keep_to, cause: Box::new(e.into()) });
                    }
                    return Err(e.into());
                }
                self.placed_again(path);
                self.design_after_undo(path);
                Some(keep_to)
            }
            None => {
                let version = self.server.version_of(&lf.item, &lf.version)?;
                self.download_to(path, &version, true)?;
                self.placed_again(path);
                self.design_after_undo(path);
                None
            }
        };
        match self.release_and_forget(&lf) {
            Ok(()) => Ok(kept),
            Err(cause) => match kept {
                Some(kept) => Err(WorkspaceError::KeptCopy { kept, cause: Box::new(cause) }),
                None => Err(cause),
            },
        }
    }

    /// Give the lease back and record the file as not checked out. Saves the state.
    fn release_and_forget(&mut self, lf: &LocalFile) -> Result<()> {
        self.server.release(&lf.item, &self.holder)?;
        let current = self.state.get(&lf.path).cloned().unwrap_or_else(|| lf.clone());
        self.state.put(LocalFile { checked_out: false, ..current });
        self.save_state()?;
        Ok(())
    }

    /// Every local copy, compared with its version and with the server.
    pub fn status(&self) -> Result<Vec<Status>> {
        let mut out = Vec::new();
        for lf in self.state.files.values() {
            let local = match self.local_sha(&lf.path)? {
                None => LocalState::Missing,
                Some(sha) if sha == lf.sha256 => LocalState::Unchanged,
                Some(_) => LocalState::Changed,
            };
            let (server_number, leased_by) = match self.server.item(&lf.item) {
                Ok(item) => {
                    let other = item.lease.filter(|l| l.holder != self.holder).map(|l| l.holder);
                    (Some(item.current.number), other)
                }
                Err(_) => (None, None),
            };
            out.push(Status {
                path: lf.path.clone(),
                item: lf.item.clone(),
                local,
                checked_out: lf.checked_out,
                number: lf.number,
                server_number,
                leased_by,
                properties_to_send: lf.properties.push.keys().cloned().collect(),
                properties_to_write: lf.properties.pull.keys().cloned().collect(),
            });
        }
        Ok(out)
    }

    fn download_to(&self, path: &ProjectPath, version: &Version, read_only: bool) -> Result<()> {
        if self.local_path(path).exists() {
            self.ensure_not_open(path)?;
        }
        let bytes = self.fetch_checked(version)?;
        replace_file(&self.local_path(path), &bytes, read_only)?;
        Ok(())
    }

    /// The bytes of `version`, checked against its SHA-256.
    fn fetch_checked(&self, version: &Version) -> Result<Vec<u8>> {
        let bytes = self.server.download(&version.id)?;
        let actual = sha256_bytes(&bytes);
        if actual != version.sha256 {
            return Err(ServerError::HashMismatch { expected: version.sha256.clone(), actual }.into());
        }
        Ok(bytes)
    }

    /// Fetch the linked versions a version names, when their files aren't local yet. A linked file
    /// that is already here is left as it is (it may be checked out, or another version).
    fn fetch_links(&mut self, version: &Version, seen: &mut BTreeSet<String>) -> Result<()> {
        for link in &version.links {
            if !seen.insert(link.version.clone()) {
                continue;
            }
            let item = self.server.item(&link.item)?;
            if self.state.get(&item.path).is_some() || self.local_path(&item.path).exists() {
                continue;
            }
            let linked = self.server.version_of(&link.item, &link.version)?;
            self.download_to(&item.path, &linked, true)?;
            self.record(&item.path, &linked, false);
            self.fetch_links(&linked, seen)?;
        }
        Ok(())
    }
}

/// The error of a step that failed after some files were added: `error` as it is when none were
/// added, else the same error with the files named.
fn after_adding(path: &ProjectPath, references: &ReferenceNote, error: WorkspaceError) -> WorkspaceError {
    if references.added.is_empty() {
        return error;
    }
    WorkspaceError::AfterAdding { path: path.clone(), added: references.added.clone(), error: Box::new(error) }
}

/// The same account on the same computer. Names are compared without case, as Windows does.
fn same_computer(a: &Holder, b: &Holder) -> bool {
    a.user.eq_ignore_ascii_case(&b.user) && a.host.eq_ignore_ascii_case(&b.host)
}

/// Where a discard keeps the changed file: `<root>/.pdm-agent/recovered/<stamp>/<project path>`,
/// or `<stamp>-2`, `<stamp>-3` and so on when that file exists.
fn recovered_path(root: &Path, stamp: &str, path: &ProjectPath) -> PathBuf {
    let recovered = root.join(crate::store::STATE_DIR).join(RECOVERED_DIR);
    let mut n = 1u32;
    loop {
        let folder = if n == 1 { stamp.to_string() } else { format!("{stamp}-{n}") };
        let kept = path.to_local(&recovered.join(folder));
        if !kept.exists() {
            return kept;
        }
        n += 1;
    }
}

/// The refusal for what `Server::path_check` answered about `path`, or `None` when the server can take it.
/// A file in the local root itself is in no project. The server refuses its path, and the agent says why in its own words.
pub(super) fn path_refusal(path: &ProjectPath, check: PathCheck) -> Option<WorkspaceError> {
    match check {
        PathCheck::Ok => None,
        PathCheck::NoProject(project) => Some(WorkspaceError::NoProject { path: path.clone(), project }),
        PathCheck::Refused(_) if !path.as_str().contains('/') => Some(WorkspaceError::NoProject { path: path.clone(), project: String::new() }),
        PathCheck::Refused(why) => Some(WorkspaceError::PathRefused { path: path.clone(), why }),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn path_refusal_says_why_the_path_is_refused() {
        let loose = ProjectPath::new("Loose.dsg").unwrap();
        let nested = ProjectPath::new("A/x.dsg").unwrap();
        assert!(path_refusal(&nested, PathCheck::Ok).is_none());
        match path_refusal(&nested, PathCheck::NoProject("A".into())) {
            Some(WorkspaceError::NoProject { project, .. }) => assert_eq!(project, "A"),
            other => panic!("{other:?}"),
        }
        let root = path_refusal(&loose, PathCheck::Refused("bad".into())).unwrap();
        assert!(matches!(&root, WorkspaceError::NoProject { project, .. } if project.is_empty()), "{root}");
        assert!(root.to_string().contains("the local root"), "{root}");
        match path_refusal(&nested, PathCheck::Refused("bad".into())) {
            Some(WorkspaceError::PathRefused { why, .. }) => assert_eq!(why, "bad"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_existing_kept_file_gets_a_suffixed_folder() {
        let root = tempfile::tempdir().unwrap();
        let bracket = ProjectPath::new("Project A/Bracket.sc").unwrap();
        let base = root.path().join(crate::store::STATE_DIR).join(RECOVERED_DIR);
        let first = recovered_path(root.path(), "2026-11-30T171526Z", &bracket);
        assert_eq!(first, base.join("2026-11-30T171526Z").join("Project A").join("Bracket.sc"));
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::write(&first, b"x").unwrap();
        let second = recovered_path(root.path(), "2026-11-30T171526Z", &bracket);
        assert_eq!(second, base.join("2026-11-30T171526Z-2").join("Project A").join("Bracket.sc"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod judge_tests {
    use super::*;
    use crate::lock::LockInfo;

    const NOW: u64 = 1000;
    const FILE: &str = "Project A/Bracket.sc";

    fn doc(name: &str, dirty: Option<bool>) -> OpenDocument {
        OpenDocument { name: name.into(), path: None, dirty, read_only: None, active: true }
    }

    /// A lock that reads, from a program that wrote `pid`, last refreshed at `refreshed`.
    fn held(pid: Option<u32>, refreshed: u64) -> LockState {
        LockState::Held(LockInfo { user: "u".into(), host: "h".into(), app: "SolidCraft".into(), opened: 0, refreshed, stale_after: 180, pid })
    }

    fn view<'a>(lock: Option<&'a LockState>, docs: &'a [OpenDocument], reachable: Option<u32>, others: Option<&'a [u32]>) -> ProgramView<'a> {
        ProgramView { connector: "solidcraft", lock, documents: Ok(docs), reachable_pid: reachable, other_windows: others }
    }

    fn judge(v: &ProgramView<'_>) -> SavedCheck {
        judge_saved(Path::new(FILE), v, NOW)
    }

    #[test]
    fn a_dirty_tab_in_the_reachable_window_is_unsaved() {
        let lock = held(Some(10), NOW);
        let docs = [doc("Bracket", Some(true))];
        let v = view(Some(&lock), &docs, Some(10), None);
        assert_eq!(judge(&v), SavedCheck::Unsaved { document: "Bracket".into(), connector: "solidcraft".into() });
    }

    #[test]
    fn a_clean_tab_in_the_reachable_window_is_saved() {
        let lock = held(Some(10), NOW);
        let docs = [doc("Bracket", Some(false))];
        let v = view(Some(&lock), &docs, Some(10), None);
        assert_eq!(judge(&v), SavedCheck::Saved);
    }

    #[test]
    fn a_lock_from_a_window_the_agent_cannot_reach_is_cant_tell() {
        let lock = held(Some(11), NOW);
        let docs = [doc("Bracket", Some(false))];
        let v = view(Some(&lock), &docs, Some(10), None);
        let result = judge(&v);
        assert!(matches!(&result, SavedCheck::CantTell(why) if why.contains("cannot reach (process 11)")), "{result:?}");
    }

    #[test]
    fn a_channel_error_is_cant_tell_never_saved() {
        let lock = held(Some(10), NOW);
        let v = ProgramView {
            connector: "solidcraft",
            lock: Some(&lock),
            documents: Err("solidcraft: busy".into()),
            reachable_pid: Some(10),
            other_windows: None,
        };
        assert_eq!(judge(&v), SavedCheck::CantTell("solidcraft: busy".into()));
    }

    #[test]
    fn a_lock_convention_with_no_lock_ignores_a_tab_of_the_same_name() {
        let lock = LockState::Absent;
        let docs = [doc("Bracket", Some(true))];
        let v = view(Some(&lock), &docs, None, None);
        assert_eq!(judge(&v), SavedCheck::Saved);
    }

    #[test]
    fn without_a_lock_convention_a_tab_of_the_same_name_counts() {
        let docs = [doc("Bracket", Some(true))];
        let v = view(None, &docs, None, None);
        assert_eq!(judge(&v), SavedCheck::Unsaved { document: "Bracket".into(), connector: "solidcraft".into() });
    }

    #[test]
    fn other_windows_that_cannot_be_reached_make_an_unmatched_file_cant_tell() {
        let lock = LockState::Absent;
        let docs = [doc("Other", Some(false))];
        let others = [17560u32];
        let v = view(Some(&lock), &docs, None, Some(&others[..]));
        let result = judge(&v);
        assert!(matches!(&result, SavedCheck::CantTell(why) if why.contains("17560")), "{result:?}");
    }

    #[test]
    fn no_other_windows_or_unknown_other_windows_is_saved() {
        let lock = LockState::Absent;
        let docs = [doc("Other", Some(false))];
        let none: &[u32] = &[];
        assert_eq!(judge(&view(Some(&lock), &docs, None, Some(none))), SavedCheck::Saved);
        assert_eq!(judge(&view(Some(&lock), &docs, None, None)), SavedCheck::Saved);
    }

    #[test]
    fn a_live_lock_with_no_matching_tab_asks_the_user() {
        let lock = held(None, NOW);
        let docs: [OpenDocument; 0] = [];
        let v = view(Some(&lock), &docs, None, None);
        let result = judge(&v);
        assert!(matches!(&result, SavedCheck::CantTell(why) if why.contains("lock file")), "{result:?}");
    }

    #[test]
    fn a_matching_tab_that_does_not_say_is_cant_tell() {
        let docs = [doc("Bracket", None)];
        let v = view(None, &docs, None, None);
        assert!(matches!(judge(&v), SavedCheck::CantTell(_)));
    }

    #[test]
    fn a_stale_lock_counts_as_not_live() {
        let lock = held(Some(10), 100);
        let docs = [doc("Bracket", Some(true))];
        let v = view(Some(&lock), &docs, Some(10), None);
        assert_eq!(judge(&v), SavedCheck::Saved);
    }
}
