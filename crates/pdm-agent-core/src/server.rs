//! What the agent needs from the PDM server, whatever server is chosen.
//!
//! The server pick is still open, so the agent reaches it only through [`Server`]. The rules the
//! check-out and check-in flows rely on are the server's to enforce:
//! - **Leases.** One holder (user and computer) at a time may check an item out.
//! - **Kept versions.** Every check-in is a new version, stored by its content and never changed.
//! - **No stale base.** A check-in names the version it started from, and is refused when that
//!   isn't the current one.
//!
//! [`MemoryServer`] keeps those rules in memory, optionally saved to a folder, for tests and
//! development. It isn't the PDM server.

use crate::hash::sha256_bytes;
use crate::lock::now_secs;
use crate::paths::ProjectPath;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Who holds a lease or made a version: a user on a computer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Holder {
    pub user: String,
    pub host: String,
}

impl Holder {
    /// The signed-in user on this computer, from the environment. The computer's name comes from
    /// the system when the environment has none, as for a systemd service.
    pub fn this_computer() -> Holder {
        let var = |names: &[&str]| names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty())).unwrap_or_default();
        Holder { user: var(&["USERNAME", "USER", "LOGNAME"]), host: host_or(var(&["COMPUTERNAME", "HOSTNAME"]), system_host_name) }
    }
}

/// The host name from the environment, else the one `system` gives.
fn host_or(from_env: String, system: impl FnOnce() -> String) -> String {
    if from_env.trim().is_empty() { system() } else { from_env }
}

/// The computer's name, as the system gives it. Empty when the system gives none.
#[cfg(unix)]
fn system_host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length, and gethostname writes at most that many bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_string()
}

/// Windows always sets COMPUTERNAME.
#[cfg(not(unix))]
fn system_host_name() -> String {
    String::new()
}

/// "user on computer", or the user only when the computer name is empty.
impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.trim().is_empty() {
            write!(f, "{}", self.user)
        } else {
            write!(f, "{} on {}", self.user, self.host)
        }
    }
}

/// How a version uses a version it links: the `kind` of a server reference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// A linked design (a component).
    #[default]
    Model,
    /// A linked assembly. The agent reads it from the server, and does not send it.
    Assembly,
    /// A design that a drawing draws.
    Drawing,
}

impl LinkKind {
    /// The text the server uses for this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::Model => "model",
            LinkKind::Assembly => "assembly",
            LinkKind::Drawing => "drawing",
        }
    }

    /// The kind that a server text names. Any other text is a model.
    pub fn from_text(text: &str) -> LinkKind {
        match text {
            "assembly" => LinkKind::Assembly,
            "drawing" => LinkKind::Drawing,
            _ => LinkKind::Model,
        }
    }
}

/// The BOM type of one use of a design, as SolidCraft names it. A use with no type is `normal`.
/// The order is the order of SolidCraft's table: normal, phantom, reference, purchased, inseparable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BomType {
    #[default]
    Normal,
    Phantom,
    Reference,
    Purchased,
    Inseparable,
}

impl BomType {
    /// The text the server and SolidCraft use for this type.
    pub fn as_str(self) -> &'static str {
        match self {
            BomType::Normal => "normal",
            BomType::Phantom => "phantom",
            BomType::Reference => "reference",
            BomType::Purchased => "purchased",
            BomType::Inseparable => "inseparable",
        }
    }

    /// The type that a text names, or `None` for a word that is not one of the five.
    pub fn parse(text: &str) -> Option<BomType> {
        match text {
            "normal" => Some(BomType::Normal),
            "phantom" => Some(BomType::Phantom),
            "reference" => Some(BomType::Reference),
            "purchased" => Some(BomType::Purchased),
            "inseparable" => Some(BomType::Inseparable),
            _ => None,
        }
    }

    /// Whether this is `normal`. Serde leaves `normal` out, so a design with no types keeps its old form.
    pub fn is_normal(&self) -> bool {
        *self == BomType::Normal
    }
}

/// A version of an item that another version uses (an assembly's part, or a design that a drawing draws).
/// `bom_type` is the type of this one use. A collapsed link (see [`collapse_links`]) is `normal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub item: String,
    pub version: String,
    #[serde(default)]
    pub kind: LinkKind,
    #[serde(default, skip_serializing_if = "BomType::is_normal")]
    pub bom_type: BomType,
}

/// A file a version uses that the agent could not match to a version in the PDM: the path as the
/// file holds it. `bom_type` is the type of this one use, as for [`Link`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unresolved {
    pub name: String,
    #[serde(default)]
    pub kind: LinkKind,
    #[serde(default, skip_serializing_if = "BomType::is_normal")]
    pub bom_type: BomType,
}

/// The most distinct versions and unresolved names that one version takes, together. The same
/// value as `pdm_core::MAX_VERSION_REFERENCES`.
pub const MAX_REFERENCES: usize = 5000;

/// The most uses of one target. The same value as `pdm_core::MAX_REFERENCE_OCCURRENCES`.
pub const MAX_OCCURRENCES: u32 = 1_000_000;

/// The most characters (not bytes) in an unresolved name. The same value as
/// `pdm_core::MAX_UNRESOLVED_REFERENCE_NAME`.
pub const MAX_UNRESOLVED_NAME: usize = 1024;

/// Why the server does not take an unresolved name, or none when it takes the name. It is the rule
/// of `pdm_core::validate_unresolved_references` for one name. The test
/// `crates/pdm-core/tests/agent_reference_rules.rs` keeps the two the same.
pub fn unresolved_name_fault(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("the name is empty")
    } else if name.chars().count() > MAX_UNRESOLVED_NAME {
        Some("the name is longer than 1024 characters")
    } else if name.chars().any(char::is_control) {
        Some("the name has a control character")
    } else {
        None
    }
}

/// What a new version uses: the versions in the PDM, and the files that are not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Uses {
    pub links: Vec<Link>,
    pub unresolved: Vec<Unresolved>,
    /// The file's links were read, so the lists are the full uses of the version, also when
    /// they are empty. False when no reader reads the file kind or the links did not read.
    pub reported: bool,
    /// Whether the design has bodies of its own, besides the versions it links. `None` when the
    /// agent could not tell (no reader, or a file that did not read).
    pub own_bodies: Option<bool>,
}

impl Uses {
    /// Uses that are only versions in the PDM.
    pub fn links(links: &[Link]) -> Uses {
        Uses { links: links.to_vec(), unresolved: Vec::new(), reported: false, own_bodies: None }
    }

    /// Whether the version uses nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many entries the version uses: its links plus its unresolved files.
    pub fn len(&self) -> usize {
        self.links.len() + self.unresolved.len()
    }
}

/// One linked version with its uses: the link (its `bom_type` is `normal`), its count as
/// [`collapse_links`] gives it, and the placements of each BOM type. Drawing uses are not in
/// `types`, and `types` is empty when the version is only drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedLink {
    pub link: Link,
    pub count: u32,
    pub types: BTreeMap<BomType, u32>,
}

/// One unresolved file with its uses, as [`TypedLink`] is for a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedUnresolved {
    pub entry: Unresolved,
    pub count: u32,
    pub types: BTreeMap<BomType, u32>,
}

/// Each linked version once, in first-seen order, with its count. Its kind is the first kind that
/// is not `Drawing`, else `Drawing`: a design that links a part and also draws it uses it as a part.
/// The count of a part is the number of its links that are not `Drawing` (its placements), so a
/// drawing of a placed part adds nothing. A version that is only drawn counts its drawing links.
pub fn collapse_links(links: &[Link]) -> Vec<(Link, u32)> {
    collapse_links_typed(links).into_iter().map(|t| (t.link, t.count)).collect()
}

/// [`collapse_links`], with the placements of each BOM type as well.
pub fn collapse_links_typed(links: &[Link]) -> Vec<TypedLink> {
    // Version id -> index in `seen`, so a long list takes linear time.
    let mut at: HashMap<&str, usize> = HashMap::new();
    // Each version: its kind and first link, then its placements, its drawings and its types.
    let mut seen: Vec<(Link, u32, u32, BTreeMap<BomType, u32>)> = Vec::new();
    for link in links {
        let i = *at.entry(link.version.as_str()).or_insert_with(|| {
            seen.push((link.clone(), 0, 0, BTreeMap::new()));
            seen.len() - 1
        });
        let (first, placements, drawings, types) = &mut seen[i];
        if first.kind == LinkKind::Drawing {
            first.kind = link.kind;
        }
        if link.kind == LinkKind::Drawing {
            *drawings = drawings.saturating_add(1);
        } else {
            *placements = placements.saturating_add(1);
            let n = types.entry(link.bom_type).or_insert(0);
            *n = n.saturating_add(1);
        }
    }
    seen.into_iter()
        .map(|(mut link, placed, drawn, types)| {
            link.bom_type = BomType::Normal;
            let count = if placed > 0 { placed } else { drawn };
            TypedLink { link, count, types: if placed > 0 { types } else { BTreeMap::new() } }
        })
        .collect()
}

/// Each unresolved file once, in first-seen order, with its count, by name. Its kind and its count
/// follow the rules of [`collapse_links`].
pub fn collapse_unresolved(list: &[Unresolved]) -> Vec<(Unresolved, u32)> {
    collapse_unresolved_typed(list).into_iter().map(|t| (t.entry, t.count)).collect()
}

/// [`collapse_unresolved`], with the uses of each BOM type as well.
pub fn collapse_unresolved_typed(list: &[Unresolved]) -> Vec<TypedUnresolved> {
    // Name -> index in `seen`, so a long list takes linear time.
    let mut at: HashMap<&str, usize> = HashMap::new();
    // Each name: its kind and first entry, then its placements, its drawings and its types.
    let mut seen: Vec<(Unresolved, u32, u32, BTreeMap<BomType, u32>)> = Vec::new();
    for entry in list {
        let i = *at.entry(entry.name.as_str()).or_insert_with(|| {
            seen.push((entry.clone(), 0, 0, BTreeMap::new()));
            seen.len() - 1
        });
        let (first, placements, drawings, types) = &mut seen[i];
        if first.kind == LinkKind::Drawing {
            first.kind = entry.kind;
        }
        if entry.kind == LinkKind::Drawing {
            *drawings = drawings.saturating_add(1);
        } else {
            *placements = placements.saturating_add(1);
            let n = types.entry(entry.bom_type).or_insert(0);
            *n = n.saturating_add(1);
        }
    }
    seen.into_iter()
        .map(|(mut entry, placed, drawn, types)| {
            entry.bom_type = BomType::Normal;
            let count = if placed > 0 { placed } else { drawn };
            TypedUnresolved { entry, count, types: if placed > 0 { types } else { BTreeMap::new() } }
        })
        .collect()
}

/// One kept version of an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub id: String,
    pub item: String,
    /// 1, 2, 3, ... within the item.
    pub number: u32,
    pub sha256: String,
    pub size: u64,
    pub by: Holder,
    /// Unix seconds.
    pub at: u64,
    #[serde(default)]
    pub links: Vec<Link>,
    /// The files the version uses that are not in the PDM. Only a server that keeps them has any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<Unresolved>,
}

/// Who has an item checked out, since when (Unix seconds).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub holder: Holder,
    pub since: u64,
}

/// An item and its current version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub path: ProjectPath,
    pub current: Version,
    pub lease: Option<Lease>,
}

/// An item's own fields that design properties map to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemFields {
    pub part_number: Option<String>,
    pub description: Option<String>,
}

/// Why the server refused or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerError {
    NotFound(String),
    /// The PDM server has no route for the request (an empty 404 or 405): an older server, or one
    /// without that feature yet. A CAM record waits for a later send.
    NoRoute(String),
    /// Someone else holds the lease.
    LeasedByOther(Lease),
    /// A check-in or release by a holder who has no lease.
    NotLeased,
    /// The check-in started from `base`, but `current` was checked in meanwhile.
    StaleBase { base: String, current: Box<Version> },
    /// The project path is already an item.
    Exists(ProjectPath),
    /// What arrived isn't what was stored.
    HashMismatch { expected: String, actual: String },
    /// The server can't be reached.
    Unavailable(String),
    /// The server refused the sign-in: the token expired or was revoked.
    SignInRefused,
    /// The server refused the references of a check-in (422), so it made no version.
    ReferencesRefused(String),
    Other(String),
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerError::NotFound(what) => write!(f, "not found on the server: {what}"),
            ServerError::NoRoute(what) => write!(f, "the PDM server has no route for {what}"),
            ServerError::LeasedByOther(l) => write!(f, "checked out by {} since {}", l.holder, l.since),
            ServerError::NotLeased => write!(f, "not checked out by you"),
            ServerError::StaleBase { base, current } => write!(
                f,
                "version {} was checked in by {} after the version you started from ({base}); get it and merge your changes",
                current.number, current.by
            ),
            ServerError::Exists(p) => write!(f, "{p} is already in the PDM"),
            ServerError::HashMismatch { expected, actual } => write!(f, "content check failed: expected {expected}, got {actual}"),
            ServerError::Unavailable(why) => write!(f, "the PDM server can't be reached: {why}"),
            ServerError::SignInRefused => write!(f, "the PDM server refused the sign-in (expired or revoked); run `pdm-agent sign-in`"),
            ServerError::ReferencesRefused(why) => write!(f, "the PDM server refused the version's references: {why}"),
            ServerError::Other(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for ServerError {}

pub type Result<T> = std::result::Result<T, ServerError>;

/// A shop file a CAM record names: the item's version `number`, whose bytes have this SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamFileRef {
    pub item: String,
    pub number: u32,
    pub sha256: String,
}

/// The piece a CAM record names: its item, the exact version, and that version's SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamPieceRef {
    pub item: String,
    pub version: String,
    pub sha256: String,
}

/// A changed line of a floor edit: `-` a line of the program as released (its line number there),
/// `+` a line of the edited copy (its line number there).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditLine {
    pub at: u32,
    pub op: String,
    pub text: String,
}

/// Which nest sheet a numbered router program cuts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterSheetRef {
    pub nest_id: String,
    pub sheet_index: u32,
    pub stage: u8,
}

/// What a CAM record is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CamEvent {
    /// The agent built the job from the template.
    Built { template: Option<CamFileRef> },
    /// The agent re-pinned the job to a new piece version.
    Refreshed { template: Option<CamFileRef> },
    /// The agent posted a program; its bytes go with the record.
    Posted {
        program: String,
        sha256: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        router_sheet: Option<RouterSheetRef>,
    },
    /// A program pulled to the floor was changed on the floor PC (decided 2026-11-25: logged on the
    /// PC and on the server for the PE; the edited program itself is never sent).
    FloorEdit {
        /// The program's record id on the server.
        program_record: String,
        file_name: String,
        sha256_before: String,
        sha256_after: String,
        size_after: u64,
        /// The changed lines; none when too large to list or the program as pulled wasn't at hand.
        lines: Option<Vec<EditLine>>,
        added: Option<u32>,
        removed: Option<u32>,
        note: String,
        /// The Windows user on the floor PC (a label).
        os_user: String,
        /// The file's modified time, Unix seconds (a label).
        file_modified: Option<u64>,
    },
}

/// A record of CAM work for the server (open question 8, decided 2026-11-24: records
/// and copies of posted programs). The id is made by the agent, so sending it again is the same
/// record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamRecord {
    pub id: String,
    pub event: CamEvent,
    pub job: ProjectPath,
    /// For a program: the piece version its job pinned, when the agent built the job.
    pub piece: Option<CamPieceRef>,
    pub posts: Vec<CamFileRef>,
    /// Labels only: a CamCraft job holds its own copy of the machine.
    pub machines: Vec<String>,
    pub connector: String,
    pub connector_version: String,
    pub shop_checked: bool,
    pub warnings: Vec<String>,
    pub workstation: String,
    /// Unix seconds.
    pub at: u64,
}

impl CamRecord {
    /// A new record id (random, UUID-shaped as the server keeps it).
    pub fn new_id() -> String {
        // 32 random hex digits (the design stamp's id), laid out as a version 4 UUID.
        let h = crate::stamp::new_design_id();
        let variant = ["8", "9", "a", "b"][usize::from(h.as_bytes()[16]) % 4];
        format!("{}-{}-4{}-{variant}{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
    }
}

/// A post a program was written with, as the server lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamPostRef {
    pub path: String,
    pub number: u32,
}

/// A posted program as the server lists it (fork change, 2026-11-25): the shop floor pulls the
/// ones the PE released.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamProgram {
    /// The record's id.
    pub id: String,
    pub job: String,
    /// Where it was written: a path in the poster's local root, or a file name.
    pub program: String,
    pub sha256: String,
    pub size: u64,
    pub piece_number: Option<u32>,
    pub posts: Vec<CamPostRef>,
    /// `released`, `withdrawn`, or none (never released).
    pub release_state: Option<String>,
    pub release_by: Option<String>,
    pub release_at: Option<String>,
    pub release_note: Option<String>,
    /// The piece or a post now has a newer version.
    pub outdated: bool,
    pub posted_by: String,
    pub posted_at: String,
}

impl CamProgram {
    pub fn released(&self) -> bool {
        self.release_state.as_deref() == Some("released")
    }

    /// The program's file name.
    pub fn file_name(&self) -> &str {
        self.program.rsplit(['/', '\\']).next().unwrap_or(&self.program)
    }
}

/// A laser nest the PDM keeps, with the sheets that have a DXF.
#[derive(Clone, Debug, PartialEq)]
pub struct NestInfo {
    pub id: String,
    pub name: String,
    pub status: String,
    pub thickness_mm: Option<f64>,
    pub material: Option<String>,
    /// The server's 0-based `sheet_index` of each sheet that has a DXF, ascending.
    pub sheets: Vec<u32>,
    /// The mounting holes the nest placed on each sheet (the sheet DXF's `MOUNT` layer), in
    /// `sheets`' order, from the nest manifest. `None` where the nest placed none.
    pub sheet_mounts: Vec<Option<NestMount>>,
}

/// The mounting (hold-down) holes the nest placed on one sheet, and what the placement achieved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NestMount {
    /// The outside cutter diameter allowed by the mounting-hole placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_tool_diameter_mm: Option<f64>,
    pub holes: Vec<NestMountHole>,
    /// The least distance (mm) of a hole centre to any part `OUTLINE`; `None` when no hole was
    /// placed.
    pub achieved_clearance_mm: Option<f64>,
    /// Whether the sheet had room for the requested holes.
    pub enough_room: bool,
    /// When the ask could not be met, what that is.
    pub note: Option<String>,
}

/// One mounting hole, in the sheet's stock coordinates (mm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NestMountHole {
    pub x: f64,
    pub y: f64,
    /// The hole's diameter, mm.
    pub diameter_mm: f64,
}

/// A job the server runs on a desktop agent (`/jobs`). It is queued, then running, then done,
/// failed or cancelled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentJob {
    pub id: String,
    pub kind: String,
    pub pool: String,
    pub payload: serde_json::Value,
    /// `queued`, `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// 0 to 100, when the runner reported one.
    pub progress: Option<u8>,
    pub progress_note: String,
    pub last_error: String,
    pub result: Option<serde_json::Value>,
    pub requested_by: Option<String>,
    pub claimed_by: Option<String>,
    pub attempts: u32,
}

impl AgentJob {
    /// Done, failed or cancelled: the job will not change again.
    pub fn is_final(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }
}

/// One row of the server's audit log, as the agent reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRow {
    /// Rows count up from 1 on the server.
    pub id: i64,
    /// For example `item.checkout`, `item.undo_checkout` or `item.checkin`.
    pub action: String,
    /// The item the row is about, when it is an item row.
    pub item: Option<String>,
}

/// The most audit rows one page holds.
const AUDIT_PAGE: usize = 200;

/// A page of audit rows after a cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditPage {
    /// Oldest first.
    pub rows: Vec<AuditRow>,
    /// The cursor for the next call.
    pub next: i64,
    /// More rows wait after `next`.
    pub more: bool,
}

/// Whether the server can take an item at a path. See [`Server::path_check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathCheck {
    /// The project exists and the path follows the server's rules.
    Ok,
    /// The project (the first part of the path) is not on the server.
    NoProject(String),
    /// The server refuses the path, for this reason.
    Refused(String),
}

/// The PDM server, as the agent uses it.
pub trait Server: Send + Sync {
    fn item(&self, id: &str) -> Result<Item>;
    /// The item at a project path, if there is one.
    fn find(&self, path: &ProjectPath) -> Result<Option<Item>>;
    /// Whether the server can take an item at `path`: the project exists and the path follows the
    /// server's rules. It changes nothing on the server.
    fn path_check(&self, path: &ProjectPath) -> Result<PathCheck> {
        let _ = path;
        Ok(PathCheck::Ok)
    }
    /// A kept version of `item`, by its id. A server with no route for one version finds it in
    /// the item's versions, so the caller names the item.
    fn version_of(&self, item: &str, id: &str) -> Result<Version>;
    /// A version's bytes, checked against its SHA-256.
    fn download(&self, version: &str) -> Result<Vec<u8>>;
    /// A new item at `path`, with these bytes as version 1.
    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> Result<Item>;
    /// Take the lease. Taking it again as its holder is fine.
    fn check_out(&self, item: &str, holder: &Holder) -> Result<Lease>;
    /// Give the lease back. Giving back a lease nobody holds is fine.
    fn release(&self, item: &str, holder: &Holder) -> Result<()>;
    /// A new version from `base`. Refused when `base` isn't current or `holder` has no lease.
    /// Bytes equal to the current version make no new version. The lease is kept or released.
    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool) -> Result<Version>;
    /// [`Server::check_in`] with a note for the version's history. A server that keeps no notes checks in without it.
    #[allow(clippy::too_many_arguments)]
    fn check_in_noted(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool, note: &str) -> Result<Version> {
        let _ = note;
        self.check_in(item, base, bytes, holder, links, keep_lease)
    }
    /// [`Server::check_in`], also with the files the version uses that are not in the PDM, and
    /// with an optional note ([`Server::check_in_noted`]). A server that keeps none of those files
    /// drops `uses.unresolved`.
    #[allow(clippy::too_many_arguments)]
    fn check_in_using(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, uses: &Uses, keep_lease: bool, note: Option<&str>) -> Result<Version> {
        match note {
            Some(note) => self.check_in_noted(item, base, bytes, holder, &uses.links, keep_lease, note),
            None => self.check_in(item, base, bytes, holder, &uses.links, keep_lease),
        }
    }
    /// Every item, for listings.
    fn items(&self) -> Result<Vec<Item>>;
    /// Every kept version of an item, oldest first.
    fn versions(&self, item: &str) -> Result<Vec<Version>>;
    /// Whether the server keeps version links (an assembly's parts). A server without them gives
    /// every version an empty link list. A server that does not know yet says yes.
    fn keeps_links(&self) -> bool {
        true
    }
    /// Whether the server keeps the files a version uses that are not in the PDM (`unresolved_references`).
    fn keeps_unresolved(&self) -> bool {
        false
    }
    /// Whether the server keeps the BOM type of each use and the design's own bodies (`bom_types`).
    /// A server without them counts every use as `normal`.
    fn keeps_bom_types(&self) -> bool {
        false
    }
    /// A quick check that the server answers and still takes the sign-in, for an agent that runs
    /// for days. A server kept in a folder has nothing to check.
    fn check(&self) -> Result<()> {
        Ok(())
    }
    /// Keep a record of CAM work: a job built or re-pinned, or a program posted (with the
    /// program's bytes). `Ok(true)` when the server already had this record id.
    fn record_cam(&self, _record: &CamRecord, _program: Option<&[u8]>) -> Result<bool> {
        Err(ServerError::Other("this server keeps no CAM records".into()))
    }
    /// The signed-in account's role (`viewer`, `editor`, `admin`); `None` where the server has
    /// no accounts (a development server: nothing is restricted).
    fn role(&self) -> Option<String> {
        None
    }
    /// The posted programs this account may see, newest first, for one job when given. Below
    /// editor: released ones only (the shop floor).
    fn cam_programs(&self, _job: Option<&str>) -> Result<Vec<CamProgram>> {
        Err(ServerError::Other("this server keeps no CAM records".into()))
    }
    /// One posted program's record; not found when this account may not see it.
    fn cam_program(&self, _id: &str) -> Result<CamProgram> {
        Err(ServerError::Other("this server keeps no CAM records".into()))
    }
    /// A posted program's bytes, exactly as posted.
    fn cam_program_file(&self, _id: &str) -> Result<Vec<u8>> {
        Err(ServerError::Other("this server keeps no CAM records".into()))
    }
    /// A laser nest: its name, status, thickness and material, and the sheets that have a DXF.
    fn nest(&self, _id: &str) -> Result<NestInfo> {
        Err(ServerError::Other("this server keeps no laser nests".into()))
    }
    /// One sheet's DXF bytes, by the server's 0-based sheet index.
    fn nest_sheet_dxf(&self, _id: &str, _sheet_index: u32) -> Result<Vec<u8>> {
        Err(ServerError::Other("this server keeps no laser nests".into()))
    }
    /// Set one property of an item (`PUT /items/{id}/properties/{key}`). The value is any JSON. A
    /// server that keeps no properties says so.
    fn set_property(&self, _item: &str, _key: &str, _value: &serde_json::Value) -> Result<()> {
        Err(ServerError::Other("this PDM server keeps no item properties".into()))
    }
    /// Every property of an item, by key. A server that keeps no properties has none.
    fn properties(&self, _item: &str) -> Result<BTreeMap<String, serde_json::Value>> {
        Ok(BTreeMap::new())
    }
    /// The item's part number and description (`GET /items/{id}`).
    fn item_fields(&self, _item: &str) -> Result<ItemFields> {
        Err(ServerError::NoRoute("GET /items/{id}".into()))
    }
    /// Change the item's description (`PUT /items/{id}`).
    fn set_description(&self, _item: &str, _text: &str) -> Result<()> {
        Err(ServerError::NoRoute("PUT /items/{id}".into()))
    }
    /// Whether an item of the organization, archived ones too, has exactly this part number.
    fn part_number_taken(&self, _number: &str) -> Result<bool> {
        Err(ServerError::NoRoute("GET /items?q=".into()))
    }
    /// Add an item at `path`, with `fields` in the create call. The server gives the item's part
    /// number to `first` ("" when it has none), and `first` returns the bytes of version 1. When
    /// `first` fails, no version is made, and the error says why. `uses` goes with version 1.
    fn add_numbered(
        &self,
        path: &ProjectPath,
        by: &Holder,
        uses: &Uses,
        fields: &ItemFields,
        first: &mut dyn FnMut(&str) -> std::result::Result<Vec<u8>, String>,
    ) -> Result<Item> {
        let _ = fields;
        let bytes = first("").map_err(ServerError::Other)?;
        self.add(path, &bytes, by, &uses.links)
    }
    /// Whether the server offers an optional feature (`GET /capabilities`). A server that does not
    /// say has none.
    fn offers(&self, _feature: &str) -> bool {
        false
    }
    /// Queue a job for a desktop agent in `pool`, with its payload.
    fn queue_job(&self, _kind: &str, _pool: &str, _payload: &serde_json::Value) -> Result<AgentJob> {
        Err(ServerError::NoRoute("agent jobs".into()))
    }
    /// Claim the oldest queued job of `pool` whose kind is in `kinds`, for this account. `None`
    /// when there is none.
    fn claim_job(&self, _pool: &str, _kinds: &[String], _lease_seconds: u32) -> Result<Option<AgentJob>> {
        Err(ServerError::NoRoute("agent jobs".into()))
    }
    /// Report this runner's pool and sheet-template tools (name and diameter),
    /// refreshing its last-seen time.
    fn report_runner(
        &self,
        _pool: &str,
        _runner_id: &str,
        _tools: Option<&serde_json::Value>,
    ) -> Result<()> {
        Err(ServerError::NoRoute("runner reports".into()))
    }
    /// Report progress on a job this account runs. Returns whether an end was asked
    /// (`cancel_requested`).
    fn job_progress(&self, _id: &str, _progress: Option<u8>, _note: Option<&str>, _lease_seconds: u32) -> Result<bool> {
        Err(ServerError::NoRoute("agent jobs".into()))
    }
    /// Finish a job this account runs: done or failed, or cancelled when an end was asked.
    fn finish_job(&self, _id: &str, _ok: bool, _result: Option<&serde_json::Value>, _error: Option<&str>) -> Result<AgentJob> {
        Err(ServerError::NoRoute("agent jobs".into()))
    }
    /// One job, by id.
    fn job(&self, _id: &str) -> Result<AgentJob> {
        Err(ServerError::NoRoute("agent jobs".into()))
    }
    /// Audit rows after the cursor `since`, oldest first, at most 200 (`GET /audit`). `None` gives
    /// no rows and the newest row id as `next`, so a watcher starts at now. A server with no
    /// audit route says so with [`ServerError::NoRoute`].
    fn audit_since(&self, _since: Option<i64>) -> Result<AuditPage> {
        Err(ServerError::NoRoute("GET /audit".into()))
    }
    /// Give back a lease that this account holds on another computer (`force=true`). A lease of
    /// another account is refused as [`Server::release`] refuses it.
    fn release_forced(&self, _item: &str, _holder: &Holder) -> Result<()> {
        Err(ServerError::NoRoute("DELETE /items/{id}/checkout?force=true".into()))
    }
    /// The host name of the server's address, without the port, when the agent knows it.
    fn portal_host(&self) -> Option<String> {
        None
    }
}

/// A job as the server keeps it in memory: the job, and whether an end was asked.
#[derive(Clone, Serialize, Deserialize)]
struct StoredJob {
    job: AgentJob,
    cancel_requested: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Inner {
    next_id: u64,
    items: BTreeMap<String, ItemRecord>,
    /// The note of each version checked in with one (version id -> note).
    #[serde(default)]
    notes: BTreeMap<String, String>,
    #[serde(skip)]
    blobs: HashMap<String, Vec<u8>>,
    /// CAM records, as the server keeps them.
    #[serde(default)]
    cam: Vec<CamRecord>,
    /// Posted programs' bytes, by record id (kept in `blobs/<sha256>`).
    #[serde(skip)]
    cam_programs: HashMap<String, Vec<u8>>,
    /// Release events of posted programs, oldest first: (record id, `released` or `withdrawn`).
    #[serde(default)]
    cam_releases: Vec<(String, String)>,
    /// Laser nests held for tests, by id: the info and each sheet's DXF by 0-based sheet index.
    #[serde(skip)]
    nests: BTreeMap<String, (NestInfo, BTreeMap<u32, Vec<u8>>)>,
    /// Item properties, by item id, then by key.
    #[serde(default)]
    properties: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Agent jobs, oldest first.
    #[serde(default)]
    jobs: Vec<StoredJob>,
    /// The account that job claims and reports answer as (tests). None means `agent`.
    #[serde(skip)]
    account: Option<String>,
    /// Test switch: the server has no agent jobs (no feature, no routes).
    #[serde(skip)]
    no_agent_jobs: bool,
    /// The audit log: check-outs, undos and check-ins, oldest first. A row's id is its place + 1.
    #[serde(default)]
    audit: Vec<AuditRow>,
    /// The uses, as sent, of the newest add or check-in that made a version (tests).
    #[serde(skip)]
    sent_uses: Option<Uses>,
    /// The account role this development server answers with (tests); none: no restriction.
    #[serde(skip)]
    role: Option<String>,
    /// Test switch: `path_check` and `add` refuse any path that contains this text.
    #[serde(skip)]
    refused_adds: Option<String>,
    /// Test switch: property and description writes fail as if the server could not be reached.
    #[serde(skip)]
    refuse_property_writes: bool,
    /// Test switch: a check-in or add that sends links or unresolved references is refused.
    #[serde(skip)]
    refuse_references: bool,
    /// Test switch: the server keeps no version links, as upstream without `version_references`.
    #[serde(skip)]
    no_links: bool,
    /// Test switch: the project names on the server, keys in lower case. None: every project exists.
    #[serde(skip)]
    projects: Option<BTreeSet<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ItemRecord {
    id: String,
    path: ProjectPath,
    versions: Vec<Version>,
    lease: Option<Lease>,
    #[serde(default)]
    part_number: String,
    #[serde(default)]
    description: String,
}

impl ItemRecord {
    fn item(&self) -> Option<Item> {
        Some(Item { id: self.id.clone(), path: self.path.clone(), current: self.versions.last()?.clone(), lease: self.lease.clone() })
    }
}

/// The first part of a path (the project name), when the server has a project list and the path's
/// project is not on it.
fn missing_project(inner: &Inner, path: &ProjectPath) -> Option<String> {
    let projects = inner.projects.as_ref()?;
    let project = path.as_str().split('/').next().unwrap_or_default();
    (!projects.contains(&project.to_lowercase())).then(|| project.to_string())
}

/// The server's rules in memory, for tests and development. With a folder, everything is saved
/// there after each change (`state.json` and `blobs/<sha256>`) and read back on open.
pub struct MemoryServer {
    inner: Mutex<Inner>,
    dir: Option<PathBuf>,
}

impl Default for MemoryServer {
    fn default() -> Self {
        MemoryServer::new()
    }
}

impl MemoryServer {
    pub fn new() -> MemoryServer {
        MemoryServer { inner: Mutex::new(Inner::default()), dir: None }
    }

    /// Test helper: the item's lease is `holder`'s from now, as a check-out on another computer
    /// would leave it. Writes an `item.checkout` row.
    pub fn lease_as(&self, item_id: &str, holder: &Holder) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(record) = inner.items.get_mut(item_id) {
                record.lease = Some(Lease { holder: holder.clone(), since: now_secs() });
            } else {
                return;
            }
            Self::audit(&mut inner, "item.checkout", item_id);
            let _ = self.persist(&inner, None);
        }
    }

    /// Test helper: the item has no lease, as after an undo in the web portal. Writes an
    /// `item.undo_checkout` row when there was a lease.
    pub fn drop_lease(&self, item_id: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            let had_lease = inner.items.get_mut(item_id).and_then(|r| r.lease.take()).is_some();
            if had_lease {
                Self::audit(&mut inner, "item.undo_checkout", item_id);
                let _ = self.persist(&inner, None);
            }
        }
    }

    /// Keep an audit row for `action` on the item `item`.
    fn audit(inner: &mut Inner, action: &str, item: &str) {
        let id = i64::try_from(inner.audit.len()).unwrap_or(i64::MAX) + 1;
        inner.audit.push(AuditRow { id, action: action.to_string(), item: Some(item.to_string()) });
    }

    /// Any kept version, by id, from any item.
    fn find_version(&self, id: &str) -> Result<Version> {
        self.lock()?
            .items
            .values()
            .flat_map(|i| &i.versions)
            .find(|v| v.id == id)
            .cloned()
            .ok_or_else(|| ServerError::NotFound(format!("version {id}")))
    }

    /// A server kept in `dir` (made when missing).
    pub fn open_dir(dir: &Path) -> std::io::Result<MemoryServer> {
        std::fs::create_dir_all(dir.join("blobs"))?;
        let state = dir.join("state.json");
        let mut inner: Inner = match std::fs::read(&state) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Inner::default(),
            Err(e) => return Err(e),
        };
        for v in inner.items.values().flat_map(|i| &i.versions) {
            if !inner.blobs.contains_key(&v.sha256) {
                let bytes = std::fs::read(dir.join("blobs").join(&v.sha256))?;
                inner.blobs.insert(v.sha256.clone(), bytes);
            }
        }
        let programs: Vec<(String, String)> = inner
            .cam
            .iter()
            .filter_map(|r| match &r.event {
                CamEvent::Posted { sha256, .. } => Some((r.id.clone(), sha256.clone())),
                _ => None,
            })
            .collect();
        for (id, sha) in programs {
            inner.cam_programs.insert(id, std::fs::read(dir.join("blobs").join(sha))?);
        }
        Ok(MemoryServer { inner: Mutex::new(inner), dir: Some(dir.to_path_buf()) })
    }

    /// The CAM records kept, oldest first.
    pub fn cam_records(&self) -> Vec<CamRecord> {
        self.inner.lock().map(|i| i.cam.clone()).unwrap_or_default()
    }

    /// A posted program's bytes, by its record id.
    pub fn cam_program_bytes(&self, record: &str) -> Option<Vec<u8>> {
        self.inner.lock().ok().and_then(|i| i.cam_programs.get(record).cloned())
    }

    /// Hold a nest for tests: its info, and each sheet's DXF bytes by 0-based sheet index.
    pub fn add_nest(&self, info: NestInfo, sheets: Vec<(u32, Vec<u8>)>) {
        if let Ok(mut i) = self.inner.lock() {
            i.nests.insert(info.id.clone(), (info, sheets.into_iter().collect()));
        }
    }

    /// Test switch: only these projects exist on the server, compared without case. Without a call,
    /// every project exists.
    pub fn set_projects(&self, names: &[&str]) {
        if let Ok(mut i) = self.inner.lock() {
            i.projects = Some(names.iter().map(|n| n.to_lowercase()).collect());
        }
    }

    /// Test switch: `path_check` and `add` refuse any path that contains `text`, as a server might refuse one.
    pub fn refuse_adds_containing(&self, text: &str) {
        if let Ok(mut i) = self.inner.lock() {
            i.refused_adds = Some(text.to_string());
        }
    }

    /// Test switch: property and description writes fail, as when the server cannot be reached.
    pub fn refuse_property_writes(&self, on: bool) {
        if let Ok(mut i) = self.inner.lock() {
            i.refuse_property_writes = on;
        }
    }

    /// Test switch: a check-in or add that sends links or unresolved references is refused as the
    /// server's 422 would be.
    pub fn refuse_references(&self, on: bool) {
        if let Ok(mut i) = self.inner.lock() {
            i.refuse_references = on;
        }
    }

    /// Test switch: the server keeps no version links, as upstream without `version_references`.
    pub fn keep_no_links(&self, on: bool) {
        if let Ok(mut i) = self.inner.lock() {
            i.no_links = on;
        }
    }

    /// Test switch: the server has no agent jobs, so every job route is missing.
    pub fn set_agent_jobs(&self, on: bool) {
        if let Ok(mut i) = self.inner.lock() {
            i.no_agent_jobs = !on;
        }
    }

    /// Test switch: the account that claims and reports jobs.
    pub fn set_account(&self, user: &str) {
        if let Ok(mut i) = self.inner.lock() {
            i.account = Some(user.to_string());
        }
    }

    /// Test: an end asked for a job. A queued job is cancelled at once. A running job gets
    /// `cancel_requested`, which its runner sees on its next progress report.
    pub fn cancel_job(&self, id: &str) -> Result<()> {
        let mut inner = self.lock()?;
        let stored = inner.jobs.iter_mut().find(|s| s.job.id == id).ok_or_else(|| ServerError::NotFound(format!("job {id}")))?;
        let status = stored.job.status.clone();
        match status.as_str() {
            "queued" => stored.job.status = "cancelled".into(),
            "running" => stored.cancel_requested = true,
            other => return Err(ServerError::Other(format!("the job is {other}; only a queued or running job can be cancelled"))),
        }
        self.persist(&inner, None)
    }

    /// Answer as an account with this role (tests of what viewers may do); none: no restriction.
    pub fn set_role(&self, role: Option<&str>) {
        if let Ok(mut i) = self.inner.lock() {
            i.role = role.map(str::to_string);
        }
    }

    /// Release a posted program to the floor, or withdraw its release (the PE, in the portal).
    pub fn set_released(&self, record: &str, released: bool) -> Result<()> {
        let mut inner = self.lock()?;
        if !inner.cam.iter().any(|r| r.id == record && matches!(r.event, CamEvent::Posted { .. })) {
            return Err(ServerError::NotFound(format!("CAM program record {record}")));
        }
        inner.cam_releases.push((record.to_string(), if released { "released" } else { "withdrawn" }.to_string()));
        self.persist(&inner, None)
    }

    fn sees_unreleased(inner: &Inner) -> bool {
        inner.role.as_deref().is_none_or(|r| matches!(r, "editor" | "admin"))
    }

    fn program_view(inner: &Inner, r: &CamRecord) -> Option<CamProgram> {
        let CamEvent::Posted { program, sha256, size, .. } = &r.event else { return None };
        let current = |item: &str| inner.items.get(item).and_then(|i| i.versions.last()).map(|v| v.number);
        let piece_number = r
            .piece
            .as_ref()
            .and_then(|p| inner.items.get(&p.item).and_then(|i| i.versions.iter().find(|v| v.id == p.version)).map(|v| v.number));
        let piece_newer = r.piece.as_ref().is_some_and(|p| matches!((current(&p.item), piece_number), (Some(c), Some(n)) if c > n));
        let post_newer = r.posts.iter().any(|f| current(&f.item).is_some_and(|n| n > f.number));
        Some(CamProgram {
            id: r.id.clone(),
            job: r.job.to_string(),
            program: program.clone(),
            sha256: sha256.clone(),
            size: *size,
            piece_number,
            posts: r
                .posts
                .iter()
                .map(|f| CamPostRef { path: inner.items.get(&f.item).map(|i| i.path.to_string()).unwrap_or_else(|| f.item.clone()), number: f.number })
                .collect(),
            release_state: inner.cam_releases.iter().rev().find(|(id, _)| *id == r.id).map(|(_, a)| a.clone()),
            release_by: None,
            release_at: None,
            release_note: None,
            outdated: piece_newer || post_newer,
            posted_by: r.workstation.clone(),
            posted_at: r.at.to_string(),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>> {
        self.inner.lock().map_err(|_| ServerError::Other("the development server's state is poisoned".into()))
    }

    /// The note a version was checked in with, if any.
    pub fn note(&self, version: &str) -> Option<String> {
        self.lock().ok()?.notes.get(version).cloned()
    }

    /// The uses, as sent, of the newest add or check-in that made a version. The versions keep
    /// the collapsed links.
    pub fn sent_uses(&self) -> Option<Uses> {
        self.lock().ok()?.sent_uses.clone()
    }

    fn persist(&self, inner: &Inner, new_blob: Option<(&str, &[u8])>) -> Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let io = |e: std::io::Error| ServerError::Other(format!("development server folder: {e}"));
        if let Some((sha, bytes)) = new_blob {
            let path = dir.join("blobs").join(sha);
            if !path.exists() {
                crate::fsutil::write_atomic(&path, bytes).map_err(io)?;
            }
        }
        let json = serde_json::to_vec_pretty(inner).map_err(|e| ServerError::Other(e.to_string()))?;
        crate::fsutil::write_atomic(&dir.join("state.json"), &json).map_err(io)
    }

    fn new_version(inner: &mut Inner, item: &str, number: u32, bytes: &[u8], by: &Holder, uses: &Uses) -> Version {
        inner.next_id += 1;
        let sha256 = sha256_bytes(bytes);
        inner.blobs.entry(sha256.clone()).or_insert_with(|| bytes.to_vec());
        Version {
            id: format!("v{}", inner.next_id),
            item: item.to_string(),
            number,
            sha256,
            size: bytes.len() as u64,
            by: by.clone(),
            at: now_secs(),
            links: collapse_links(&uses.links).into_iter().map(|(link, _)| link).collect(),
            unresolved: collapse_unresolved(&uses.unresolved).into_iter().map(|(entry, _)| entry).collect(),
        }
    }
}

/// Why the server would refuse these uses (its 422), or none when it would take them.
fn references_refused(inner: &Inner, uses: &Uses) -> Option<String> {
    if uses.is_empty() {
        return None;
    }
    if inner.refuse_references {
        return Some("the test server refuses references".into());
    }
    // The limit counts distinct targets, as the server counts them.
    let distinct = collapse_links(&uses.links).len() + collapse_unresolved(&uses.unresolved).len();
    if distinct > MAX_REFERENCES {
        return Some(format!("{distinct} references, more than the {MAX_REFERENCES} a version takes"));
    }
    let known = |id: &str| inner.items.values().flat_map(|i| &i.versions).any(|v| v.id == id);
    uses.links.iter().find(|link| !known(&link.version)).map(|link| format!("version {} is not in the PDM", link.version))
}

/// The account job claims answer as: the test account, else `agent`.
fn account_of(inner: &Inner) -> String {
    inner.account.clone().unwrap_or_else(|| "agent".into())
}

/// A job this account runs. Another status, or another claimer, is refused.
fn running_job<'a>(inner: &'a mut Inner, id: &str, account: &str) -> Result<&'a mut StoredJob> {
    let stored = inner.jobs.iter_mut().find(|s| s.job.id == id).ok_or_else(|| ServerError::NotFound(format!("job {id}")))?;
    if stored.job.status != "running" || stored.job.claimed_by.as_deref() != Some(account) {
        return Err(ServerError::Other(format!("the job is {}, or another runner holds it", stored.job.status)));
    }
    Ok(stored)
}

impl Server for MemoryServer {
    fn record_cam(&self, record: &CamRecord, program: Option<&[u8]>) -> Result<bool> {
        let mut inner = self.lock()?;
        if inner.cam.iter().any(|r| r.id == record.id) {
            return Ok(true);
        }
        // The same checks as the server: the piece version is the item's, with the hash; each shop
        // file is the item's numbered version, with the hash; a program comes with its bytes.
        let find = |item: &str, pick: &dyn Fn(&Version) -> bool| inner.items.get(item).and_then(|i| i.versions.iter().find(|v| pick(v)).cloned());
        match (&record.piece, &record.event) {
            (Some(p), _) => {
                let v = find(&p.item, &|v| v.id == p.version).ok_or_else(|| ServerError::NotFound(format!("version {} of item {}", p.version, p.item)))?;
                if v.sha256 != p.sha256 {
                    return Err(ServerError::HashMismatch { expected: p.sha256.clone(), actual: v.sha256 });
                }
            }
            (None, CamEvent::Posted { .. } | CamEvent::FloorEdit { .. }) => {}
            (None, _) => return Err(ServerError::Other("a CAM job record names its piece".into())),
        }
        if let CamEvent::FloorEdit { program_record, sha256_before, .. } = &record.event {
            // The program is a posted one here, and the copy started as its bytes.
            match inner.cam.iter().find(|r| r.id == *program_record).map(|r| &r.event) {
                Some(CamEvent::Posted { sha256, .. }) if sha256 == sha256_before => {}
                Some(CamEvent::Posted { sha256, .. }) => {
                    return Err(ServerError::HashMismatch { expected: sha256_before.clone(), actual: sha256.clone() });
                }
                _ => return Err(ServerError::NotFound(format!("CAM program record {program_record}"))),
            }
        }
        let template = match &record.event {
            CamEvent::Built { template } | CamEvent::Refreshed { template } => template.as_ref(),
            CamEvent::Posted { .. } | CamEvent::FloorEdit { .. } => None,
        };
        for f in template.into_iter().chain(&record.posts) {
            let v = find(&f.item, &|v| v.number == f.number).ok_or_else(|| ServerError::NotFound(format!("item {} version {}", f.item, f.number)))?;
            if v.sha256 != f.sha256 {
                return Err(ServerError::HashMismatch { expected: f.sha256.clone(), actual: v.sha256 });
            }
        }
        let mut blob = None;
        if let CamEvent::Posted { sha256, .. } = &record.event {
            let bytes = program.ok_or_else(|| ServerError::Other("a posted program's record comes with the program".into()))?;
            let actual = sha256_bytes(bytes);
            if &actual != sha256 {
                return Err(ServerError::HashMismatch { expected: sha256.clone(), actual });
            }
            inner.cam_programs.insert(record.id.clone(), bytes.to_vec());
            blob = Some((actual, bytes.to_vec()));
        }
        inner.cam.push(record.clone());
        self.persist(&inner, blob.as_ref().map(|(s, b)| (s.as_str(), b.as_slice())))?;
        Ok(false)
    }

    fn role(&self) -> Option<String> {
        self.lock().ok().and_then(|i| i.role.clone())
    }

    fn keeps_unresolved(&self) -> bool {
        true
    }

    fn keeps_links(&self) -> bool {
        !self.lock().is_ok_and(|i| i.no_links)
    }

    fn cam_programs(&self, job: Option<&str>) -> Result<Vec<CamProgram>> {
        let inner = self.lock()?;
        let all = Self::sees_unreleased(&inner);
        Ok(inner
            .cam
            .iter()
            .rev()
            .filter(|r| job.is_none_or(|j| r.job.as_str() == j))
            .filter_map(|r| Self::program_view(&inner, r))
            .filter(|p| all || p.released())
            .collect())
    }

    fn cam_program(&self, id: &str) -> Result<CamProgram> {
        let inner = self.lock()?;
        let all = Self::sees_unreleased(&inner);
        inner
            .cam
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| Self::program_view(&inner, r))
            .filter(|p| all || p.released())
            .ok_or_else(|| ServerError::NotFound(format!("CAM program record {id}")))
    }

    fn cam_program_file(&self, id: &str) -> Result<Vec<u8>> {
        self.cam_program(id)?;
        self.lock()?.cam_programs.get(id).cloned().ok_or_else(|| ServerError::NotFound(format!("CAM program record {id}")))
    }

    fn nest(&self, id: &str) -> Result<NestInfo> {
        self.lock()?.nests.get(id).map(|(info, _)| info.clone()).ok_or_else(|| ServerError::NotFound(format!("laser nest {id}")))
    }

    fn nest_sheet_dxf(&self, id: &str, sheet_index: u32) -> Result<Vec<u8>> {
        let inner = self.lock()?;
        let (_, sheets) = inner.nests.get(id).ok_or_else(|| ServerError::NotFound(format!("laser nest {id}")))?;
        sheets.get(&sheet_index).cloned().ok_or_else(|| ServerError::NotFound(format!("sheet {sheet_index} of laser nest {id}")))
    }

    fn set_property(&self, item: &str, key: &str, value: &serde_json::Value) -> Result<()> {
        let mut inner = self.lock()?;
        if inner.refuse_property_writes {
            return Err(ServerError::Unavailable("the test server refuses property writes".into()));
        }
        if !inner.items.contains_key(item) {
            return Err(ServerError::NotFound(format!("item {item}")));
        }
        inner.properties.entry(item.to_string()).or_default().insert(key.to_string(), value.clone());
        self.persist(&inner, None)
    }

    fn properties(&self, item: &str) -> Result<BTreeMap<String, serde_json::Value>> {
        let inner = self.lock()?;
        if !inner.items.contains_key(item) {
            return Err(ServerError::NotFound(format!("item {item}")));
        }
        Ok(inner.properties.get(item).cloned().unwrap_or_default())
    }

    fn item_fields(&self, item: &str) -> Result<ItemFields> {
        let inner = self.lock()?;
        let record = inner.items.get(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        Ok(ItemFields { part_number: Some(record.part_number.clone()), description: Some(record.description.clone()) })
    }

    fn set_description(&self, item: &str, text: &str) -> Result<()> {
        let mut inner = self.lock()?;
        if inner.refuse_property_writes {
            return Err(ServerError::Unavailable("the test server refuses property writes".into()));
        }
        let record = inner.items.get_mut(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        record.description = text.to_string();
        self.persist(&inner, None)
    }

    fn part_number_taken(&self, number: &str) -> Result<bool> {
        Ok(self.lock()?.items.values().any(|r| r.part_number == number))
    }

    fn add_numbered(
        &self,
        path: &ProjectPath,
        by: &Holder,
        uses: &Uses,
        fields: &ItemFields,
        first: &mut dyn FnMut(&str) -> std::result::Result<Vec<u8>, String>,
    ) -> Result<Item> {
        // The part number is chosen under the lock, then `first` runs without it.
        let number = {
            let inner = self.lock()?;
            if let Some(project) = missing_project(&inner, path) {
                return Err(ServerError::Other(format!("project {project:?} isn't on the PDM server; projects are made in the portal first")));
            }
            if inner.items.values().any(|i| i.path.key() == path.key()) {
                return Err(ServerError::Exists(path.clone()));
            }
            if inner.refused_adds.as_deref().is_some_and(|text| path.as_str().contains(text)) {
                return Err(ServerError::Other(format!("the test server refuses {path}")));
            }
            if let Some(why) = references_refused(&inner, uses) {
                return Err(ServerError::ReferencesRefused(why));
            }
            match fields.part_number.as_deref().filter(|s| !s.is_empty()) {
                Some(given) => {
                    if inner.items.values().any(|i| i.part_number == given) {
                        return Err(ServerError::Other(format!("part number {given} is taken")));
                    }
                    given.to_string()
                }
                None => {
                    let mut n = inner.next_id + 1;
                    loop {
                        let candidate = format!("PN-{n:06}");
                        if !inner.items.values().any(|i| i.part_number == candidate) {
                            break candidate;
                        }
                        n += 1;
                    }
                }
            }
        };
        let bytes = first(&number).map_err(ServerError::Other)?;
        let mut inner = self.lock()?;
        if inner.items.values().any(|i| i.path.key() == path.key()) {
            return Err(ServerError::Exists(path.clone()));
        }
        inner.next_id += 1;
        let id = format!("i{}", inner.next_id);
        let v = MemoryServer::new_version(&mut inner, &id, 1, &bytes, by, uses);
        inner.sent_uses = Some(uses.clone());
        let record = ItemRecord {
            id: id.clone(),
            path: path.clone(),
            versions: vec![v.clone()],
            lease: None,
            part_number: number,
            description: fields.description.clone().unwrap_or_default(),
        };
        let item = record.item().ok_or_else(|| ServerError::Other("an item with no version".into()))?;
        inner.items.insert(id, record);
        self.persist(&inner, Some((&v.sha256, &bytes)))?;
        Ok(item)
    }

    fn offers(&self, feature: &str) -> bool {
        feature == "agent_jobs" && self.lock().is_ok_and(|i| !i.no_agent_jobs)
    }

    fn queue_job(&self, kind: &str, pool: &str, payload: &serde_json::Value) -> Result<AgentJob> {
        let mut inner = self.lock()?;
        if inner.no_agent_jobs {
            return Err(ServerError::NoRoute("agent jobs".into()));
        }
        inner.next_id += 1;
        let job = AgentJob {
            id: format!("job{}", inner.next_id),
            kind: kind.into(),
            pool: pool.into(),
            payload: payload.clone(),
            status: "queued".into(),
            progress: None,
            progress_note: String::new(),
            last_error: String::new(),
            result: None,
            requested_by: Some(account_of(&inner)),
            claimed_by: None,
            attempts: 0,
        };
        inner.jobs.push(StoredJob { job: job.clone(), cancel_requested: false });
        self.persist(&inner, None)?;
        Ok(job)
    }

    fn claim_job(&self, pool: &str, kinds: &[String], _lease_seconds: u32) -> Result<Option<AgentJob>> {
        let mut inner = self.lock()?;
        if inner.no_agent_jobs {
            return Err(ServerError::NoRoute("agent jobs".into()));
        }
        let account = account_of(&inner);
        // No lease expiry here: a claimed job stays with its runner until it reports.
        let Some(stored) = inner.jobs.iter_mut().find(|s| s.job.status == "queued" && s.job.pool == pool && kinds.contains(&s.job.kind)) else {
            return Ok(None);
        };
        stored.job.status = "running".into();
        stored.job.claimed_by = Some(account);
        stored.job.attempts += 1;
        let out = stored.job.clone();
        self.persist(&inner, None)?;
        Ok(Some(out))
    }

    fn job_progress(&self, id: &str, progress: Option<u8>, note: Option<&str>, _lease_seconds: u32) -> Result<bool> {
        let mut inner = self.lock()?;
        let account = account_of(&inner);
        let stored = running_job(&mut inner, id, &account)?;
        if let Some(p) = progress {
            stored.job.progress = Some(p.min(100));
        }
        if let Some(n) = note {
            stored.job.progress_note = n.to_string();
        }
        let cancel = stored.cancel_requested;
        self.persist(&inner, None)?;
        Ok(cancel)
    }

    fn finish_job(&self, id: &str, ok: bool, result: Option<&serde_json::Value>, error: Option<&str>) -> Result<AgentJob> {
        let mut inner = self.lock()?;
        let account = account_of(&inner);
        let stored = running_job(&mut inner, id, &account)?;
        stored.job.status = if stored.cancel_requested {
            "cancelled"
        } else if ok {
            "done"
        } else {
            "failed"
        }
        .into();
        stored.job.result = result.cloned();
        stored.job.last_error = error.unwrap_or_default().to_string();
        let out = stored.job.clone();
        self.persist(&inner, None)?;
        Ok(out)
    }

    fn job(&self, id: &str) -> Result<AgentJob> {
        self.lock()?.jobs.iter().find(|s| s.job.id == id).map(|s| s.job.clone()).ok_or_else(|| ServerError::NotFound(format!("job {id}")))
    }

    fn item(&self, id: &str) -> Result<Item> {
        self.lock()?.items.get(id).and_then(ItemRecord::item).ok_or_else(|| ServerError::NotFound(format!("item {id}")))
    }

    fn find(&self, path: &ProjectPath) -> Result<Option<Item>> {
        Ok(self.lock()?.items.values().find(|i| i.path.key() == path.key()).and_then(ItemRecord::item))
    }

    fn path_check(&self, path: &ProjectPath) -> Result<PathCheck> {
        let inner = self.lock()?;
        if let Some(project) = missing_project(&inner, path) {
            return Ok(PathCheck::NoProject(project));
        }
        if inner.refused_adds.as_deref().is_some_and(|text| path.as_str().contains(text)) {
            return Ok(PathCheck::Refused(format!("the test server refuses {path}")));
        }
        Ok(PathCheck::Ok)
    }

    fn version_of(&self, _item: &str, id: &str) -> Result<Version> {
        self.find_version(id)
    }

    fn download(&self, version: &str) -> Result<Vec<u8>> {
        let v = self.find_version(version)?;
        let inner = self.lock()?;
        let bytes = inner.blobs.get(&v.sha256).cloned().ok_or_else(|| ServerError::NotFound(format!("the content of {version}")))?;
        let actual = sha256_bytes(&bytes);
        if actual != v.sha256 {
            return Err(ServerError::HashMismatch { expected: v.sha256, actual });
        }
        Ok(bytes)
    }

    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> Result<Item> {
        self.add_numbered(path, by, &Uses::links(links), &ItemFields::default(), &mut |_| Ok(bytes.to_vec()))
    }

    fn check_out(&self, item: &str, holder: &Holder) -> Result<Lease> {
        let mut inner = self.lock()?;
        let record = inner.items.get_mut(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        let lease = match record.lease.clone() {
            // A renewal by the holder keeps the lease's start, as the server does.
            Some(l) if &l.holder == holder => l,
            Some(l) => return Err(ServerError::LeasedByOther(l)),
            None => {
                let lease = Lease { holder: holder.clone(), since: now_secs() };
                record.lease = Some(lease.clone());
                lease
            }
        };
        // The server writes a check-out row on each renewal too.
        Self::audit(&mut inner, "item.checkout", item);
        self.persist(&inner, None)?;
        Ok(lease)
    }

    fn release(&self, item: &str, holder: &Holder) -> Result<()> {
        let mut inner = self.lock()?;
        let record = inner.items.get_mut(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        match &record.lease {
            Some(l) if &l.holder != holder => Err(ServerError::LeasedByOther(l.clone())),
            Some(_) => {
                record.lease = None;
                Self::audit(&mut inner, "item.undo_checkout", item);
                self.persist(&inner, None)
            }
            None => Ok(()),
        }
    }

    fn release_forced(&self, item: &str, holder: &Holder) -> Result<()> {
        let mut inner = self.lock()?;
        let record = inner.items.get_mut(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        match record.lease.clone() {
            // The same account may end its own lease from any computer.
            Some(l) if !l.holder.user.eq_ignore_ascii_case(&holder.user) => Err(ServerError::LeasedByOther(l)),
            Some(_) => {
                record.lease = None;
                Self::audit(&mut inner, "item.undo_checkout", item);
                self.persist(&inner, None)
            }
            None => Ok(()),
        }
    }

    fn audit_since(&self, since: Option<i64>) -> Result<AuditPage> {
        let inner = self.lock()?;
        let Some(after) = since else {
            let next = inner.audit.last().map_or(0, |r| r.id);
            return Ok(AuditPage { rows: Vec::new(), next, more: false });
        };
        let waiting = inner.audit.iter().filter(|r| r.id > after).count();
        let rows: Vec<AuditRow> = inner.audit.iter().filter(|r| r.id > after).take(AUDIT_PAGE).cloned().collect();
        let next = rows.last().map_or(after, |r| r.id);
        Ok(AuditPage { more: waiting > rows.len(), rows, next })
    }

    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool) -> Result<Version> {
        self.check_in_using(item, base, bytes, holder, &Uses::links(links), keep_lease, None)
    }

    fn check_in_using(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, uses: &Uses, keep_lease: bool, note: Option<&str>) -> Result<Version> {
        let mut inner = self.lock()?;
        let record = inner.items.get(item).ok_or_else(|| ServerError::NotFound(format!("item {item}")))?;
        match &record.lease {
            Some(l) if &l.holder == holder => {}
            Some(l) => return Err(ServerError::LeasedByOther(l.clone())),
            None => return Err(ServerError::NotLeased),
        }
        let current = record.versions.last().cloned().ok_or_else(|| ServerError::Other("an item with no version".into()))?;
        if current.id != base {
            return Err(ServerError::StaleBase { base: base.to_string(), current: Box::new(current) });
        }
        if let Some(why) = references_refused(&inner, uses) {
            return Err(ServerError::ReferencesRefused(why));
        }
        let sha = sha256_bytes(bytes);
        let version = if sha == current.sha256 {
            current
        } else {
            let v = MemoryServer::new_version(&mut inner, item, current.number + 1, bytes, holder, uses);
            inner.sent_uses = Some(uses.clone());
            if let Some(r) = inner.items.get_mut(item) {
                r.versions.push(v.clone());
            }
            v
        };
        if let Some(note) = note
            && version.id != base
        {
            inner.notes.insert(version.id.clone(), note.to_string());
        }
        if !keep_lease && let Some(r) = inner.items.get_mut(item) {
            r.lease = None;
        }
        Self::audit(&mut inner, "item.checkin", item);
        self.persist(&inner, Some((&version.sha256, bytes)))?;
        Ok(version)
    }

    fn check_in_noted(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool, note: &str) -> Result<Version> {
        self.check_in_using(item, base, bytes, holder, &Uses::links(links), keep_lease, Some(note))
    }

    fn items(&self) -> Result<Vec<Item>> {
        Ok(self.lock()?.items.values().filter_map(ItemRecord::item).collect())
    }

    fn versions(&self, item: &str) -> Result<Vec<Version>> {
        self.lock()?.items.get(item).map(|i| i.versions.clone()).ok_or_else(|| ServerError::NotFound(format!("item {item}")))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_name_fault_follows_the_servers_rule() {
        assert_eq!(unresolved_name_fault(""), Some("the name is empty"));
        assert_eq!(unresolved_name_fault("a"), None);
        assert_eq!(unresolved_name_fault(&"é".repeat(1024)), None);
        assert_eq!(unresolved_name_fault(&"é".repeat(1025)), Some("the name is longer than 1024 characters"));
        assert_eq!(unresolved_name_fault("a\nb"), Some("the name has a control character"));
        assert_eq!(unresolved_name_fault("a\u{7f}b"), Some("the name has a control character"));
    }

    #[test]
    fn the_host_name_comes_from_the_system_when_the_environment_has_none() {
        assert_eq!(host_or(String::new(), || "box1".into()), "box1");
        assert_eq!(host_or("  ".into(), || "box1".into()), "box1");
        assert_eq!(host_or("PC1".into(), || "box1".into()), "PC1");
    }

    #[cfg(unix)]
    #[test]
    fn the_system_gives_a_host_name() {
        assert!(!system_host_name().is_empty());
    }

    fn me() -> Holder {
        Holder { user: "designer".into(), host: "PC1".into() }
    }
    fn other() -> Holder {
        Holder { user: "engineer".into(), host: "PC2".into() }
    }
    fn p(s: &str) -> ProjectPath {
        ProjectPath::new(s).unwrap()
    }

    #[test]
    fn leases_versions_and_stale_bases() {
        let s = MemoryServer::new();
        let item = s.add(&p("A/Bracket.sc"), b"one", &me(), &[]).unwrap();
        assert_eq!(item.current.number, 1);
        assert!(matches!(s.add(&p("a/bracket.SC"), b"x", &me(), &[]), Err(ServerError::Exists(_))) == cfg!(any(windows, target_os = "macos")));
        assert_eq!(s.find(&p("A/Bracket.sc")).unwrap().unwrap().id, item.id);

        // No lease, no check-in.
        assert_eq!(s.check_in(&item.id, &item.current.id, b"two", &me(), &[], false), Err(ServerError::NotLeased));
        s.check_out(&item.id, &me()).unwrap();
        s.check_out(&item.id, &me()).unwrap();
        assert!(matches!(s.check_out(&item.id, &other()), Err(ServerError::LeasedByOther(l)) if l.holder == me()));

        let v2 = s.check_in(&item.id, &item.current.id, b"two", &me(), &[], true).unwrap();
        assert_eq!(v2.number, 2);
        // Starting again from version 1 is a stale base.
        match s.check_in(&item.id, &item.current.id, b"three", &me(), &[], false) {
            Err(ServerError::StaleBase { current, .. }) => assert_eq!(current.number, 2),
            other => panic!("{other:?}"),
        }
        // Same bytes: no new version; the lease goes back.
        let same = s.check_in(&item.id, &v2.id, b"two", &me(), &[], false).unwrap();
        assert_eq!(same.id, v2.id);
        assert!(s.item(&item.id).unwrap().lease.is_none());
        // Every version is kept.
        assert_eq!(s.download(&item.current.id).unwrap(), b"one");
        assert_eq!(s.download(&v2.id).unwrap(), b"two");
    }

    #[test]
    fn release_rules() {
        let s = MemoryServer::new();
        let item = s.add(&p("A.sc"), b"x", &me(), &[]).unwrap();
        s.release(&item.id, &me()).unwrap();
        s.check_out(&item.id, &other()).unwrap();
        assert!(matches!(s.release(&item.id, &me()), Err(ServerError::LeasedByOther(_))));
        s.release(&item.id, &other()).unwrap();
    }

    #[test]
    fn a_folder_server_comes_back_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let s = MemoryServer::open_dir(dir.path()).unwrap();
            let item = s.add(&p("A/B.sc"), b"one", &me(), &[]).unwrap();
            s.check_out(&item.id, &me()).unwrap();
            s.check_in(&item.id, &item.current.id, b"two", &me(), &[], true).unwrap();
            item.id
        };
        let s = MemoryServer::open_dir(dir.path()).unwrap();
        let item = s.item(&id).unwrap();
        assert_eq!(item.current.number, 2);
        assert_eq!(item.lease.map(|l| l.holder), Some(me()));
        assert_eq!(s.download(&item.current.id).unwrap(), b"two");
        let next = s.add(&p("C.sc"), b"c", &me(), &[]).unwrap();
        assert_ne!(next.id, id, "ids keep counting after a reopen");
    }

    #[test]
    fn a_noted_check_in_keeps_its_note_and_an_unchanged_one_keeps_none() {
        let s = MemoryServer::new();
        let item = s.add(&p("A/Note.sc"), b"one", &me(), &[]).unwrap();
        s.check_out(&item.id, &me()).unwrap();
        let v2 = s.check_in_noted(&item.id, &item.current.id, b"two", &me(), &[], true, "version 2 note").unwrap();
        assert_eq!(s.note(&v2.id).as_deref(), Some("version 2 note"));
        assert_eq!(s.note(&item.current.id), None, "a plain add has no note");
        // The same bytes again: no new version, and the note stays as it was.
        let again = s.check_in_noted(&item.id, &v2.id, b"two", &me(), &[], true, "not kept").unwrap();
        assert_eq!(again.id, v2.id);
        assert_eq!(s.note(&v2.id).as_deref(), Some("version 2 note"));

        let other = s.add(&p("A/Same.sc"), b"same", &me(), &[]).unwrap();
        s.check_out(&other.id, &me()).unwrap();
        let same = s.check_in_noted(&other.id, &other.current.id, b"same", &me(), &[], true, "not kept").unwrap();
        assert_eq!(same.id, other.current.id);
        assert_eq!(s.note(&same.id), None, "an unchanged check-in keeps no note");
    }

    #[test]
    fn an_add_gets_a_number_and_keeps_its_fields() {
        let s = MemoryServer::new();
        let plain = s.add(&p("A/Plain.sc"), b"one", &me(), &[]).unwrap();
        let pn = s.item_fields(&plain.id).unwrap().part_number.unwrap();
        assert!(pn.starts_with("PN-"), "{pn}");

        let fields = ItemFields { part_number: Some("ACME-1".into()), description: Some("Bracket".into()) };
        let mut seen = String::new();
        let item = s
            .add_numbered(&p("A/Bracket.sc"), &me(), &Uses::default(), &fields, &mut |number| {
                seen = number.to_string();
                Ok(b"two".to_vec())
            })
            .unwrap();
        assert_eq!(seen, "ACME-1");
        assert_eq!(s.item_fields(&item.id).unwrap(), fields);

        assert!(s.add_numbered(&p("A/Other.sc"), &me(), &Uses::default(), &fields, &mut |_| Ok(b"x".to_vec())).is_err());
        assert!(s.part_number_taken("ACME-1").unwrap());
        assert!(!s.part_number_taken("acme-1").unwrap());
    }

    #[test]
    fn a_failed_first_makes_no_item() {
        let s = MemoryServer::new();
        let err = s.add_numbered(&p("A/Bracket.sc"), &me(), &Uses::default(), &ItemFields::default(), &mut |_| Err("no".into())).unwrap_err();
        assert_eq!(err, ServerError::Other("no".into()));
        assert!(s.find(&p("A/Bracket.sc")).unwrap().is_none());
    }

    #[test]
    fn descriptions_and_refused_property_writes() {
        let s = MemoryServer::new();
        let item = s.add(&p("A/B.sc"), b"one", &me(), &[]).unwrap();
        s.set_description(&item.id, "Bracket").unwrap();
        assert_eq!(s.item_fields(&item.id).unwrap().description.as_deref(), Some("Bracket"));

        s.refuse_property_writes(true);
        assert!(matches!(s.set_description(&item.id, "Plate"), Err(ServerError::Unavailable(_))));
        assert!(matches!(s.set_property(&item.id, "license", &serde_json::json!("MIT")), Err(ServerError::Unavailable(_))));
        assert_eq!(s.item_fields(&item.id).unwrap().description.as_deref(), Some("Bracket"));
        assert!(s.properties(&item.id).unwrap().is_empty());

        s.refuse_property_writes(false);
        s.set_description(&item.id, "Plate").unwrap();
        s.set_property(&item.id, "license", &serde_json::json!("MIT")).unwrap();
        assert_eq!(s.item_fields(&item.id).unwrap().description.as_deref(), Some("Plate"));
        assert_eq!(s.properties(&item.id).unwrap().get("license"), Some(&serde_json::json!("MIT")));
    }

    #[test]
    fn a_folder_server_keeps_part_numbers_and_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let s = MemoryServer::open_dir(dir.path()).unwrap();
            let fields = ItemFields { part_number: Some("ACME-2".into()), description: Some("Plate".into()) };
            s.add_numbered(&p("A/B.sc"), &me(), &Uses::default(), &fields, &mut |_| Ok(b"one".to_vec())).unwrap().id
        };
        let s = MemoryServer::open_dir(dir.path()).unwrap();
        assert_eq!(s.item_fields(&id).unwrap(), ItemFields { part_number: Some("ACME-2".into()), description: Some("Plate".into()) });
        assert!(s.part_number_taken("ACME-2").unwrap());
    }

    fn a_nest(id: &str, status: &str, sheets: Vec<u32>) -> NestInfo {
        let sheet_mounts = vec![None; sheets.len()];
        NestInfo { id: id.into(), name: "Panel A".into(), status: status.into(), thickness_mm: Some(18.0), material: Some("Birch ply".into()), sheet_mounts, sheets }
    }

    #[test]
    fn a_test_server_serves_an_added_nest() {
        let s = MemoryServer::new();
        let info = a_nest("n1", "completed", vec![0, 2]);
        s.add_nest(info.clone(), vec![(0, b"sheet one".to_vec()), (2, b"sheet three".to_vec())]);
        assert_eq!(s.nest("n1").unwrap(), info);
        assert_eq!(s.nest_sheet_dxf("n1", 0).unwrap(), b"sheet one");
        assert_eq!(s.nest_sheet_dxf("n1", 2).unwrap(), b"sheet three");
    }

    #[test]
    fn an_unknown_nest_or_sheet_is_an_error() {
        let s = MemoryServer::new();
        s.add_nest(a_nest("n1", "completed", vec![0]), vec![(0, b"one".to_vec())]);
        assert!(s.nest("nope").is_err());
        assert!(s.nest_sheet_dxf("nope", 0).is_err());
        assert!(s.nest_sheet_dxf("n1", 1).is_err(), "sheet 1 has no DXF on this nest");
    }

    #[test]
    fn a_property_is_set_and_read_and_a_second_set_replaces_it() {
        let s = MemoryServer::new();
        let item = s.add(&p("Parts/Pin.sc"), b"pin", &me(), &[]).unwrap();
        assert!(s.properties(&item.id).unwrap().is_empty());
        s.set_property(&item.id, "split.count", &serde_json::json!(2)).unwrap();
        s.set_property(&item.id, "split.note", &serde_json::json!("first")).unwrap();
        s.set_property(&item.id, "split.note", &serde_json::json!("second")).unwrap();
        let got = s.properties(&item.id).unwrap();
        assert_eq!(got.get("split.count"), Some(&serde_json::json!(2)));
        assert_eq!(got.get("split.note"), Some(&serde_json::json!("second")));
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn an_unknown_item_has_no_properties() {
        let s = MemoryServer::new();
        assert!(matches!(s.set_property("nope", "k", &serde_json::json!(1)), Err(ServerError::NotFound(_))));
        assert!(matches!(s.properties("nope"), Err(ServerError::NotFound(_))));
    }

    #[test]
    fn a_folder_server_keeps_a_property_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let s = MemoryServer::open_dir(dir.path()).unwrap();
            let item = s.add(&p("Parts/Pin.sc"), b"pin", &me(), &[]).unwrap();
            s.set_property(&item.id, "split.count", &serde_json::json!(3)).unwrap();
            item.id
        };
        let s = MemoryServer::open_dir(dir.path()).unwrap();
        assert_eq!(s.properties(&id).unwrap().get("split.count"), Some(&serde_json::json!(3)));
    }

    #[test]
    fn a_holder_with_no_computer_name_shows_the_user_only() {
        assert_eq!(me().to_string(), "designer on PC1");
        assert_eq!(Holder { user: "Me Myself".into(), host: String::new() }.to_string(), "Me Myself");
        assert_eq!(Holder { user: "Me Myself".into(), host: "  ".into() }.to_string(), "Me Myself");
    }

    #[test]
    fn a_stale_base_names_the_author_with_and_without_a_computer_name() {
        for (by, shown) in [(other(), "engineer on PC2"), (Holder { user: "engineer".into(), host: String::new() }, "engineer")] {
            let s = MemoryServer::new();
            let item = s.add(&p("A/Bracket.sc"), b"one", &me(), &[]).unwrap();
            let v1 = item.current.id.clone();
            s.check_out(&item.id, &by).unwrap();
            s.check_in(&item.id, &v1, b"two", &by, &[], false).unwrap();
            s.check_out(&item.id, &me()).unwrap();
            let e = s.check_in(&item.id, &v1, b"three", &me(), &[], false).unwrap_err();
            assert!(matches!(e, ServerError::StaleBase { .. }), "{e:?}");
            assert_eq!(
                e.to_string(),
                format!("version 2 was checked in by {shown} after the version you started from ({v1}); get it and merge your changes")
            );
        }
    }

    fn kinds(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn a_job_is_claimed_once_by_its_pool_and_kind() {
        let s = MemoryServer::new();
        let payload = serde_json::json!({"piece": "Parts/Box.sc"});
        let queued = s.queue_job("cam.build", "cam", &payload).unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.requested_by.as_deref(), Some("agent"));
        // Another pool, or a kind not listed, gets nothing.
        assert!(s.claim_job("sheets", &kinds(&["cam.build"]), 300).unwrap().is_none());
        assert!(s.claim_job("cam", &kinds(&["cam.sheet"]), 300).unwrap().is_none());
        let claimed = s.claim_job("cam", &kinds(&["cam.build", "cam.sheet"]), 300).unwrap().unwrap();
        assert_eq!((claimed.id.as_str(), claimed.status.as_str(), claimed.claimed_by.as_deref()), (queued.id.as_str(), "running", Some("agent")));
        assert_eq!(claimed.attempts, 1);
        assert_eq!(claimed.payload, payload);
        assert!(s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap().is_none(), "a running job is not claimed again");
    }

    #[test]
    fn the_oldest_queued_job_is_claimed_first() {
        let s = MemoryServer::new();
        let first = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        let second = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        assert_eq!(s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap().unwrap().id, first.id);
        assert_eq!(s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap().unwrap().id, second.id);
    }

    #[test]
    fn progress_and_finish_need_the_running_job_and_its_claimer() {
        let s = MemoryServer::new();
        let job = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        // Not running yet.
        let e = s.job_progress(&job.id, Some(5), None, 300).unwrap_err();
        assert_eq!(e.to_string(), "the job is queued, or another runner holds it");
        assert!(s.finish_job(&job.id, true, None, None).is_err());
        s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap();
        // Another runner cannot report on it.
        s.set_account("other");
        assert!(s.job_progress(&job.id, Some(5), None, 300).is_err());
        assert!(s.finish_job(&job.id, true, None, None).is_err());
        s.set_account("agent");
        let cancel = s.job_progress(&job.id, Some(50), Some("Built"), 300).unwrap();
        assert!(!cancel);
        let seen = s.job(&job.id).unwrap();
        assert_eq!((seen.progress, seen.progress_note.as_str()), (Some(50), "Built"));
        let done = s.finish_job(&job.id, true, Some(&serde_json::json!({"posted": []})), None).unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.result, Some(serde_json::json!({"posted": []})));
        assert!(done.is_final());
        assert!(s.finish_job(&job.id, true, None, None).is_err(), "a finished job takes no more reports");
    }

    #[test]
    fn a_failed_finish_keeps_its_error() {
        let s = MemoryServer::new();
        let job = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap();
        let failed = s.finish_job(&job.id, false, None, Some("the piece has a newer version")).unwrap();
        assert_eq!((failed.status.as_str(), failed.last_error.as_str()), ("failed", "the piece has a newer version"));
        assert!(failed.is_final());
    }

    #[test]
    fn a_cancelled_queued_job_never_runs() {
        let s = MemoryServer::new();
        let job = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        s.cancel_job(&job.id).unwrap();
        assert_eq!(s.job(&job.id).unwrap().status, "cancelled");
        assert!(s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap().is_none());
    }

    #[test]
    fn a_cancelled_running_job_is_asked_to_end_and_ends_cancelled() {
        let s = MemoryServer::new();
        let job = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        s.claim_job("cam", &kinds(&["cam.build"]), 300).unwrap();
        s.cancel_job(&job.id).unwrap();
        assert_eq!(s.job(&job.id).unwrap().status, "running", "the runner is still on it");
        assert!(s.job_progress(&job.id, Some(60), None, 300).unwrap(), "the runner sees the end");
        let ended = s.finish_job(&job.id, false, None, Some("ended")).unwrap();
        assert_eq!(ended.status, "cancelled");
        assert!(s.cancel_job(&job.id).is_err(), "a finished job cannot be cancelled");
    }

    #[test]
    fn a_server_without_agent_jobs_says_so() {
        let s = MemoryServer::new();
        assert!(s.offers("agent_jobs"));
        s.set_agent_jobs(false);
        assert!(!s.offers("agent_jobs"));
        assert_eq!(s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap_err(), ServerError::NoRoute("agent jobs".into()));
        assert!(matches!(s.claim_job("cam", &kinds(&["cam.build"]), 300), Err(ServerError::NoRoute(_))));
        assert!(matches!(MemoryServer::new().job("nope"), Err(ServerError::NotFound(_))));
    }

    #[test]
    fn a_folder_server_keeps_its_jobs_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let s = MemoryServer::open_dir(dir.path()).unwrap();
        let job = s.queue_job("cam.sheet", "cam", &serde_json::json!({"post": false})).unwrap();
        s.claim_job("cam", &kinds(&["cam.sheet"]), 300).unwrap();
        drop(s);
        let s = MemoryServer::open_dir(dir.path()).unwrap();
        assert_eq!(s.job(&job.id).unwrap().status, "running");
        s.finish_job(&job.id, true, None, None).unwrap();
        let next = s.queue_job("cam.build", "cam", &serde_json::json!({})).unwrap();
        assert_ne!(next.id, job.id, "ids keep counting after a reopen");
    }

    fn lk(item: &str, version: &str, kind: LinkKind) -> Link {
        Link { item: item.into(), version: version.into(), kind, bom_type: BomType::Normal }
    }

    #[test]
    fn links_collapse_by_version_in_first_seen_order_with_the_kind_rule() {
        let got = collapse_links(&[
            lk("i", "a", LinkKind::Drawing),
            lk("i", "b", LinkKind::Assembly),
            lk("i", "a", LinkKind::Model),
            lk("i", "b", LinkKind::Drawing),
            lk("i", "a", LinkKind::Assembly),
            lk("i", "c", LinkKind::Drawing),
            lk("i", "c", LinkKind::Drawing),
        ]);
        // a: a drawing, then a model, then an assembly: a model, placed 2 times. The drawing adds nothing.
        // b keeps its assembly kind and its one placement. c is drawn only, 2 times.
        assert_eq!(got, vec![(lk("i", "a", LinkKind::Model), 2), (lk("i", "b", LinkKind::Assembly), 1), (lk("i", "c", LinkKind::Drawing), 2)]);
        assert!(collapse_links(&[]).is_empty());
    }

    #[test]
    fn unresolved_names_collapse_by_name_with_the_same_kind_rule() {
        let u = |name: &str, kind| Unresolved { name: name.into(), kind, bom_type: BomType::Normal };
        let got = collapse_unresolved(&[u("x.dxf", LinkKind::Drawing), u("y.dxf", LinkKind::Model), u("x.dxf", LinkKind::Model)]);
        assert_eq!(got, vec![(u("x.dxf", LinkKind::Model), 1), (u("y.dxf", LinkKind::Model), 1)]);
    }

    #[test]
    fn a_drawing_of_a_placed_part_adds_nothing_to_its_count() {
        // Two placements and a drawing: 2. The drawing first: still a model, still 2.
        assert_eq!(collapse_links(&[lk("i", "a", LinkKind::Model), lk("i", "a", LinkKind::Model), lk("i", "a", LinkKind::Drawing)]), vec![(lk("i", "a", LinkKind::Model), 2)]);
        assert_eq!(collapse_links(&[lk("i", "a", LinkKind::Drawing), lk("i", "a", LinkKind::Model), lk("i", "a", LinkKind::Model)]), vec![(lk("i", "a", LinkKind::Model), 2)]);
        let u = |name: &str, kind| Unresolved { name: name.into(), kind, bom_type: BomType::Normal };
        assert_eq!(collapse_unresolved(&[u("n.sc", LinkKind::Model), u("n.sc", LinkKind::Drawing), u("n.sc", LinkKind::Model)]), vec![(u("n.sc", LinkKind::Model), 2)]);
    }

    #[test]
    fn a_link_kind_has_its_three_texts_and_anything_else_is_a_model() {
        for (kind, text) in [(LinkKind::Model, "model"), (LinkKind::Assembly, "assembly"), (LinkKind::Drawing, "drawing")] {
            assert_eq!(kind.as_str(), text);
            assert_eq!(LinkKind::from_text(text), kind);
        }
        assert_eq!(LinkKind::from_text("Drawing"), LinkKind::Model);
        assert_eq!(LinkKind::from_text(""), LinkKind::Model);
    }

    #[test]
    fn bom_types_round_trip_and_normal_stays_out_of_the_json() {
        for t in [BomType::Normal, BomType::Phantom, BomType::Reference, BomType::Purchased, BomType::Inseparable] {
            assert_eq!(BomType::parse(t.as_str()), Some(t));
        }
        assert_eq!(BomType::parse("Phantom"), None);
        assert_eq!(BomType::parse(""), None);
        let plain = serde_json::to_value(lk("i", "a", LinkKind::Model)).unwrap();
        assert!(plain.get("bom_type").is_none(), "{plain}");
        let typed = Link { bom_type: BomType::Purchased, ..lk("i", "a", LinkKind::Model) };
        assert_eq!(serde_json::to_value(&typed).unwrap()["bom_type"], "purchased");
        let back: Link = serde_json::from_value(serde_json::json!({ "item": "i", "version": "a" })).unwrap();
        assert_eq!(back.bom_type, BomType::Normal);
    }

    #[test]
    fn typed_collapse_counts_each_type_and_leaves_drawings_out() {
        let typed = |t: BomType| Link { bom_type: t, ..lk("i", "a", LinkKind::Model) };
        let got = collapse_links_typed(&[typed(BomType::Phantom), typed(BomType::Normal), typed(BomType::Phantom), lk("i", "a", LinkKind::Drawing)]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].count, 3);
        assert_eq!(got[0].types, BTreeMap::from([(BomType::Normal, 1), (BomType::Phantom, 2)]));
        assert_eq!(got[0].link.bom_type, BomType::Normal, "the collapsed link is normal");
        // Only a drawing: the count is the drawings and no type is counted.
        let drawn = collapse_links_typed(&[lk("i", "b", LinkKind::Drawing)]);
        assert_eq!((drawn[0].count, drawn[0].types.is_empty()), (1, true));
        // The plain collapse is the same count as before.
        assert_eq!(collapse_links(&[typed(BomType::Reference), typed(BomType::Purchased)]), vec![(lk("i", "a", LinkKind::Model), 2)]);
    }

    #[test]
    fn a_check_in_keeps_its_collapsed_links_and_unresolved_names() {
        let s = MemoryServer::new();
        let part = s.add(&p("A/Part.sc"), b"part", &me(), &[]).unwrap();
        let item = s.add(&p("A/Asm.sc"), b"asm", &me(), &[]).unwrap();
        s.check_out(&item.id, &me()).unwrap();
        let uses = Uses {
            links: vec![lk(&part.id, &part.current.id, LinkKind::Model), lk(&part.id, &part.current.id, LinkKind::Model)],
            unresolved: vec![Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Drawing, bom_type: BomType::Normal }, Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Drawing, bom_type: BomType::Normal }],
            reported: false,
            own_bodies: None,
        };
        let v2 = s.check_in_using(&item.id, &item.current.id, b"asm two", &me(), &uses, true, None).unwrap();
        assert_eq!(v2.links, vec![lk(&part.id, &part.current.id, LinkKind::Model)]);
        assert_eq!(v2.unresolved, vec![Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Drawing, bom_type: BomType::Normal }]);
        let kept = s.versions(&item.id).unwrap();
        assert_eq!(kept[1].unresolved, v2.unresolved);
        assert!(kept[0].unresolved.is_empty());
    }

    #[test]
    fn refused_references_make_no_version_and_a_plain_check_in_still_works() {
        let s = MemoryServer::new();
        let part = s.add(&p("A/Part.sc"), b"part", &me(), &[]).unwrap();
        let item = s.add(&p("A/Asm.sc"), b"asm", &me(), &[]).unwrap();
        s.check_out(&item.id, &me()).unwrap();
        let uses = Uses::links(&[lk(&part.id, &part.current.id, LinkKind::Model)]);
        s.refuse_references(true);
        let e = s.check_in_using(&item.id, &item.current.id, b"two", &me(), &uses, true, None).unwrap_err();
        assert!(matches!(e, ServerError::ReferencesRefused(_)), "{e:?}");
        assert_eq!(s.versions(&item.id).unwrap().len(), 1, "no version is made");

        let v2 = s.check_in_using(&item.id, &item.current.id, b"two", &me(), &Uses::default(), true, None).unwrap();
        assert_eq!(v2.number, 2);
        assert!(v2.links.is_empty());
    }

    #[test]
    fn a_link_to_an_unknown_version_is_refused() {
        let s = MemoryServer::new();
        let item = s.add(&p("A/Asm.sc"), b"asm", &me(), &[]).unwrap();
        s.check_out(&item.id, &me()).unwrap();
        let stray = Uses::links(&[lk(&item.id, "no-such-version", LinkKind::Model)]);
        let e = s.check_in_using(&item.id, &item.current.id, b"two", &me(), &stray, true, None).unwrap_err();
        assert!(matches!(e, ServerError::ReferencesRefused(ref why) if why.contains("no-such-version")), "{e:?}");
        assert_eq!(s.versions(&item.id).unwrap().len(), 1);
    }

    #[test]
    fn an_add_with_uses_keeps_them_on_version_one() {
        let s = MemoryServer::new();
        let part = s.add(&p("A/Part.sc"), b"part", &me(), &[]).unwrap();
        let uses = Uses {
            links: vec![lk(&part.id, &part.current.id, LinkKind::Drawing)],
            unresolved: vec![Unresolved { name: "x.dxf".into(), kind: LinkKind::Model, bom_type: BomType::Normal }],
            reported: false,
            own_bodies: None,
        };
        let item = s.add_numbered(&p("A/Asm.sc"), &me(), &uses, &ItemFields::default(), &mut |_| Ok(b"asm".to_vec())).unwrap();
        assert_eq!(item.current.links, uses.links);
        assert_eq!(item.current.unresolved, uses.unresolved);

        s.refuse_references(true);
        let e = s.add_numbered(&p("A/Other.sc"), &me(), &uses, &ItemFields::default(), &mut |_| Ok(b"x".to_vec())).unwrap_err();
        assert!(matches!(e, ServerError::ReferencesRefused(_)), "{e:?}");
        assert!(s.find(&p("A/Other.sc")).unwrap().is_none());
    }
}
