//! Pushing a piece into CAM, for any connector that offers `cam_build_job`.
//!
//! - **Pinned copy** [decided 2026-11-22]: the job uses a copy of the piece's **checked-in**
//!   version, downloaded from the server, never the designer's working copy. Unsaved or
//!   unchecked-in design edits never reach CAM. The copy is read-only.
//! - **Layout:** `<cam_jobs_dir>/<piece path without its extension>/`, holding the job
//!   (`<name>.camproj` for CamCraft) and `model/<piece file>`. Pieces with the same name in
//!   different folders get different job folders.
//! - **New piece version:** [`refresh_pinned`] replaces the pinned copy (temp file, then rename)
//!   in every job of that piece and records the new version. [`refresh_jobs`] also has each job's
//!   CAM program import the new version into the job (`cam_refresh_model`), since the program keeps
//!   its own copy. A window that has the job open
//!   imports the model again by itself (CamCraft's linked model). A `.sc` job whose new version the
//!   CAM program refuses becomes a STEP job in [`refresh_jobs`].
//! - **Records:** `<root>/.pdm-agent/cam.json` maps each job to its piece and pinned version, and
//!   lists the programs posted. **The server keeps them too** (open question 8, decided
//!   2026-11-24: records and copies of posted programs): each job built or re-pinned and each
//!   program posted is queued in `cam.json`'s outbox, with an exact copy of the program in
//!   `.pdm-agent/cam-outbox/`, and sent by [`send_cam_records`]. Building and posting never wait
//!   for the server; what it can't take now waits for the next try.
//! - **A replaced model is refused** ([`check_pinned`]): before posting, the pinned copy must
//!   still be the version it pins, so a file slid into the job folder can't become a program.
//! - **Shop files** (with `shop_dir` set): a CAM program reads its post from disk every time it
//!   posts, with no check of its own (CamCraft: see `pdm_agent_camcraft::job`). So [`post_job`] asks the
//!   connector which posts the job reads *now* (`cam_job_files`), and posts only when each is a
//!   file in the shop folder that is the PDM's checked-in version and, as far as the server can
//!   say, the newest; a job with no machine, or a post from the CAM program's own folder, is
//!   refused. The posts are hashed again after posting, and each program posted is recorded with
//!   the versions that wrote it. [`push_to_cam`] checks the template and the new job the same way
//!   and records them. Machines and tools are copies inside the job (from the template), so only
//!   their labels are recorded; the agent can't prove a job's machine copy matches a `.mch`.
//!   Without `shop_dir` nothing about shop files is checked, and the result says so.

use crate::connector::{CHECK_PLACE_STEP, Connector, ConnectorError, IMPORT_MODEL_STEP, Operation, extension_of};
use crate::fsutil::{file_error, make_folder, read_file, replace_file, set_read_only, write_atomic};
use crate::hash::{sha256_bytes, sha256_file};
use crate::lock::now_secs;
use crate::paths::ProjectPath;
use crate::place::{Expect, Planned, plan_for};
use crate::registry::Registry;
use crate::server::{CamEvent, CamFileRef, CamPieceRef, CamProgram, CamRecord, EditLine, ServerError};
use crate::store::STATE_DIR;
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

const CAM_FILE: &str = "cam.json";
/// 2: shop file pins and the record of posted programs. 3: the outbox of records for the server,
/// and each job's machine labels. 4: programs pulled to this PC (the shop floor). 5: the last floor
/// edit logged for each pulled copy. 6: sheet jobs (built from a nested sheet DXF, not a piece). 7: STEP
/// jobs (each job's version digest, and a STEP job's pinned copy and the CAM program's refusal). A
/// newer file is refused, never overwritten (an older agent would drop what it doesn't read).
const CAM_FORMAT: u32 = 7;
/// Each pulled program as pulled (`<sha256>`), to compare a floor edit with.
const PRISTINE_DIR: &str = "cam-pulled";
/// The changed lines of each floor edit logged (`<record id>.txt`), beside the agent's log.
const FLOOR_EDITS_DIR: &str = "floor-edits";
/// Copies of posted programs waiting for the server, in the state folder.
const OUTBOX_DIR: &str = "cam-outbox";
/// The temp folders for STEP exports, in the state folder.
const STEP_DIR: &str = "cam-step";
/// Posted programs kept in the records, newest last.
const MAX_POSTED: usize = 1000;

/// A shop file a job used: its PDM item and version, and that version's content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShopPin {
    pub path: ProjectPath,
    pub item: String,
    pub number: u32,
    pub sha256: String,
}

impl fmt::Display for ShopPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} v{}", self.path, self.number)
    }
}

/// One program posted through the agent, and what wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posted {
    pub job: ProjectPath,
    /// The program file written.
    pub out: String,
    /// Unix seconds.
    pub at: u64,
    /// The piece version the job pins, when the agent built the job.
    pub number: Option<u32>,
    pub connector: String,
    /// Whether the shop files were checked (`shop_dir` set).
    pub shop_checked: bool,
    /// The posts that wrote it (empty when not checked).
    pub posts: Vec<ShopPin>,
    /// The job's machine labels (a label only: the machine is a copy inside the job).
    pub machines: Vec<String>,
    /// What couldn't be confirmed at the time.
    pub warnings: Vec<String>,
}

/// One CAM job the agent built, and the piece version it pins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamJob {
    pub job: ProjectPath,
    pub piece: ProjectPath,
    pub item: String,
    pub version: String,
    pub number: u32,
    /// The file the CAM program links to: the pinned copy, or for a STEP job the STEP copy exported from it.
    pub model: ProjectPath,
    /// The digest of that file.
    pub model_sha256: String,
    /// The connector that built it.
    pub connector: String,
    /// What the connector reported when it built the job (template, program version, steps).
    pub built: Value,
    /// Unix seconds.
    pub at: u64,
    /// The shop template it was built from, when shop files were checked.
    #[serde(default)]
    pub template: Option<ShopPin>,
    /// The posts the job read when it was built, when shop files were checked. Posting checks
    /// the job as it is then; these are the record.
    #[serde(default)]
    pub posts: Vec<ShopPin>,
    /// The job's machine labels when it was built, when shop files were checked.
    #[serde(default)]
    pub machines: Vec<String>,
    /// The checked-in version's digest. A record from before format 7 has none: there `model` is the
    /// pinned copy, so `model_sha256` is that digest ([`CamJob::version_digest`]).
    #[serde(default)]
    pub version_sha256: String,
    /// For a STEP job: the pinned copy of the checked-in design, which `model` was exported from.
    /// None when the CAM program links the pinned copy itself.
    #[serde(default)]
    pub pinned: Option<ProjectPath>,
    /// For a STEP job: the CAM program's words when it refused the pinned copy.
    #[serde(default)]
    pub step_reason: Option<String>,
}

impl CamJob {
    /// The checked-in version's digest: `version_sha256`, or `model_sha256` in an older record.
    pub fn version_digest(&self) -> &str {
        if self.version_sha256.is_empty() { &self.model_sha256 } else { &self.version_sha256 }
    }

    /// The pinned copy of the checked-in version: `pinned` for a STEP job, else `model`.
    pub fn pinned_copy(&self) -> &ProjectPath {
        self.pinned.as_ref().unwrap_or(&self.model)
    }

    /// Whether the CAM program links a STEP copy of the design.
    pub fn is_step(&self) -> bool {
        self.pinned.is_some()
    }
}

/// A job built from a nested sheet DXF ([`push_sheet_to_cam`]): the sheet is the job's geometry,
/// as a pinned model is a piece job's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetJob {
    pub job: ProjectPath,
    /// The nested sheet DXF it was built from.
    pub sheet: ProjectPath,
    pub sheet_sha256: String,
    /// The sheet's PDM item and version, when it is checked in and the file was that version.
    #[serde(default)]
    pub item: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub number: Option<u32>,
    /// The connector that built it.
    pub connector: String,
    /// What the connector reported (template, operations with their depth source and hold).
    pub built: Value,
    /// Unix seconds.
    pub at: u64,
    #[serde(default)]
    pub template: Option<ShopPin>,
    #[serde(default)]
    pub posts: Vec<ShopPin>,
    #[serde(default)]
    pub machines: Vec<String>,
}

impl SheetJob {
    fn piece_ref(&self) -> Option<CamPieceRef> {
        Some(CamPieceRef { item: self.item.clone()?, version: self.version.clone()?, sha256: self.sheet_sha256.clone() })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamRecords {
    pub format: u32,
    /// By the job's [`ProjectPath::key`].
    pub jobs: BTreeMap<String, CamJob>,
    /// Sheet jobs, by the job's [`ProjectPath::key`].
    #[serde(default)]
    pub sheets: BTreeMap<String, SheetJob>,
    /// Programs posted through the agent, oldest first.
    #[serde(default)]
    pub posted: Vec<Posted>,
    /// Records for the server not sent yet, oldest first.
    #[serde(default)]
    pub outbox: Vec<Outgoing>,
    /// Released programs pulled to this PC (the shop floor), one per file.
    #[serde(default)]
    pub pulled: Vec<Pulled>,
}

/// A released program pulled to this PC: which record, where, and its bytes then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pulled {
    pub record: String,
    pub job: String,
    pub program: String,
    /// The file written, a full path.
    pub file: String,
    pub sha256: String,
    /// Unix seconds.
    pub at: u64,
    /// The hash of the last floor edit of this copy that was logged, so each edited state is
    /// logged once.
    #[serde(default)]
    pub logged_sha: Option<String>,
}

impl Default for CamRecords {
    fn default() -> Self {
        CamRecords { format: CAM_FORMAT, jobs: BTreeMap::new(), sheets: BTreeMap::new(), posted: Vec::new(), outbox: Vec::new(), pulled: Vec::new() }
    }
}

impl CamRecords {
    fn file(root: &Path) -> PathBuf {
        root.join(STATE_DIR).join(CAM_FILE)
    }

    pub fn load(root: &Path) -> std::io::Result<CamRecords> {
        let file = CamRecords::file(root);
        match read_file(&file) {
            Ok(bytes) => {
                let r: CamRecords = serde_json::from_slice(&bytes).map_err(|e| std::io::Error::other(format!("{} doesn't read: {e}", file.display())))?;
                if r.format > CAM_FORMAT {
                    return Err(std::io::Error::other(format!("{} format {} is newer than this agent reads", file.display(), r.format)));
                }
                Ok(r)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CamRecords::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        let mut this = self.clone();
        this.format = CAM_FORMAT;
        let file = CamRecords::file(root);
        if let Some(dir) = file.parent() {
            make_folder(dir)?;
        }
        write_atomic(&file, &serde_json::to_vec_pretty(&this).map_err(std::io::Error::other)?)
    }

    pub fn of_piece(&self, piece: &ProjectPath) -> Vec<&CamJob> {
        self.jobs.values().filter(|j| j.piece.key() == piece.key()).collect()
    }
}

#[derive(Debug)]
pub enum CamError {
    /// No configured connector offers `cam_build_job` now.
    NoCamConnector(String),
    NotInPdm(ProjectPath),
    /// A job is already there; the agent never builds over one.
    JobExists(ProjectPath),
    Server(ServerError),
    /// The CAM program refused or failed; its words.
    Connector(String),
    /// The CAM program refused the design, and the STEP copy failed too: both reasons.
    StepFallback { refused: String, failed: String },
    /// The design program rebuilt a body of the design differently and the setting refuses it: the note.
    Rebuilt(String),
    /// The job's pinned model isn't the checked-in version it pins any more.
    ModelReplaced { model: ProjectPath, number: u32 },
    /// The job's own copy of its model (inside the CAM program's file) isn't the pinned version.
    ModelNotImported { job: ProjectPath, model: ProjectPath, number: u32 },
    /// The job holds no model linked to its pinned copy.
    ModelNotLinked { job: ProjectPath, model: ProjectPath },
    /// A sheet job's sheet DXF isn't the file it was built from any more.
    SheetReplaced { sheet: ProjectPath },
    /// The shop files the job reads (or its template) aren't the PDM's checked-in, current ones.
    Shop(Vec<String>),
    /// The signed-in account may not do this (a viewer building or posting CAM jobs).
    NotAllowed(String),
    /// Pulling a program to the floor was refused (not released, or a file would be lost).
    Pull(String),
    Io(String),
}

impl fmt::Display for CamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CamError::NoCamConnector(why) => write!(f, "no CAM connector can build a job now: {why}"),
            CamError::NotInPdm(p) => write!(f, "{p} isn't in the PDM"),
            CamError::JobExists(p) => write!(f, "{p} already exists; the agent never builds over a job (refresh its model instead)"),
            CamError::Server(e) => write!(f, "{e}"),
            CamError::Connector(e) => write!(f, "{e}"),
            CamError::StepFallback { refused, failed } => write!(f, "{refused}. The agent then tried a STEP copy of the design, and that failed too: {failed}"),
            CamError::Rebuilt(note) => write!(f, "{note}"),
            CamError::ModelReplaced { model, number } => write!(
                f,
                "{model} isn't the checked-in version {number} it was pinned to (replaced, edited or gone), so CAM would use the wrong geometry; re-pin it with `pdm-agent cam-refresh <piece>`"
            ),
            CamError::ModelNotImported { job, model, number } => write!(
                f,
                "{job} still holds another copy of {model} than its pinned version {number}, so the program would cut other geometry. Run `pdm-agent cam-refresh <piece>` (or pdm_cam_refresh), or open the job in the CAM program and save it"
            ),
            CamError::ModelNotLinked { job, model } => write!(
                f,
                "{job} holds no model linked to its pinned copy {model}, so the agent can't tell which geometry it cuts. Build the job again"
            ),
            CamError::SheetReplaced { sheet } => write!(
                f,
                "{sheet} isn't the sheet the job was built from (replaced, edited or gone), so the program would cut other parts; build a new sheet job"
            ),
            CamError::Shop(problems) => write!(f, "not done, the shop files aren't the PDM's: {}", problems.join("; ")),
            CamError::NotAllowed(why) | CamError::Pull(why) => write!(f, "{why}"),
            CamError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CamError {}

impl From<std::io::Error> for CamError {
    fn from(e: std::io::Error) -> Self {
        CamError::Io(e.to_string())
    }
}

impl From<ServerError> for CamError {
    fn from(e: ServerError) -> Self {
        CamError::Server(e)
    }
}

/// The connector to use for `op`: by id, or the first that offers it now.
fn connector_for<'r>(registry: &'r mut Registry, id: Option<&str>, op: Operation) -> Result<&'r mut Box<dyn Connector>, CamError> {
    let id = match id {
        Some(id) => id.to_string(),
        None => registry
            .iter_mut()
            .find_map(|c| c.operations().contains(&op).then(|| c.info().id.clone()))
            .ok_or_else(|| CamError::NoCamConnector(format!("none offers {op}")))?,
    };
    registry.by_id(&id).ok_or(CamError::NoCamConnector(format!("no connector `{id}`")))
}

/// `file` as a shop file: under the local root's `shop_dir`, recorded in the PDM, its content its
/// recorded version's, and that version the newest the server knows. When the server can't be
/// reached the version can't be confirmed newest: a warning, not a refusal [proposal].
fn shop_file(ws: &Workspace, shop_dir: &ProjectPath, file: &Path, what: &str, warnings: &mut Vec<String>) -> Result<ShopPin, String> {
    let root = ws.root();
    if !file.is_absolute() {
        return Err(format!("{what} {} is a relative path, which the CAM program reads from wherever it runs", file.display()));
    }
    let pp = ProjectPath::from_local(root, file)
        .ok_or_else(|| format!("{what} {} isn't under the local root, so it isn't a PDM shop file", file.display()))?;
    if !pp.key().starts_with(&format!("{}/", shop_dir.key())) {
        return Err(format!("{what} {pp} isn't in the shop folder {shop_dir}"));
    }
    let lf = ws.state().get(&pp).ok_or_else(|| format!("{what} {pp} isn't in the PDM (add it to the shop folder first)"))?;
    let sha = sha256_file(file).map(|(s, _)| s).map_err(|e| format!("{what} {pp}: {e}"))?;
    if sha != lf.sha256 {
        return Err(format!("{what} {pp} isn't its checked-in version {} (changed, being edited, or replaced): check it in, or get it again", lf.number));
    }
    match ws.server().item(&lf.item) {
        Ok(item) if item.current.number != lf.number => {
            return Err(format!("{what} {pp}: version {} is on the server and this computer has {}; get the latest first", item.current.number, lf.number));
        }
        Ok(_) => {}
        Err(ServerError::Unavailable(e)) => warnings.push(format!("the server couldn't confirm {pp} v{} is the newest ({e})", lf.number)),
        Err(e) => return Err(format!("{what} {pp}: {e}")),
    }
    Ok(ShopPin { path: pp, item: lf.item.clone(), number: lf.number, sha256: sha })
}

/// This computer's copy of `file`, when `file` is another computer's shop file: not under the
/// local root, and in a folder whose last parts are the shop folder's (compared without case).
fn shop_twin(root: &Path, shop_dir: &ProjectPath, file: &Path) -> Option<PathBuf> {
    if !file.is_absolute() || ProjectPath::from_local(root, file).is_some() {
        return None;
    }
    let text = file.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = text.split('/').filter(|s| !s.is_empty()).collect();
    let dir: Vec<&str> = shop_dir.as_str().split('/').collect();
    if parts.len() < dir.len() + 1 {
        return None;
    }
    let (folders, name) = parts.split_at(parts.len() - 1);
    let tail = &folders[folders.len() - dir.len()..];
    if !tail.iter().zip(&dir).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    Some(shop_dir.to_local(root).join(name[0]))
}

/// A post the job names on another computer, judged as this computer's copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repoint {
    /// The setup, or `None` for the job's own post.
    pub setup: Option<String>,
    /// The path the job names, as CamCraft reported it.
    pub from: String,
    /// This computer's copy, in the shop folder.
    pub to: ProjectPath,
}

/// What a check of a job's shop files found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShopCheck {
    /// The posts it reads, each once.
    pub posts: Vec<ShopPin>,
    /// Its machine labels.
    pub machines: Vec<String>,
    /// Posts the job names on another computer, judged as this computer's copies.
    pub repointed: Vec<Repoint>,
    pub warnings: Vec<String>,
}

/// Judge a connector's `cam_job_files` answer: every post a shop file (see [`shop_file`]), no
/// post from the CAM program's own folder, a machine everywhere, and nothing the connector
/// couldn't read. All problems are listed together.
pub fn check_job_shop(ws: &Workspace, shop_dir: &ProjectPath, files: &Value) -> Result<ShopCheck, CamError> {
    let mut problems: Vec<String> = files["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let mut check = ShopCheck::default();
    let place = |v: &Value| v["setup"].as_str().map(|s| format!("setup {s}")).unwrap_or_else(|| "the job".into());
    // Every job reads at least one post and carries at least one machine entry; an answer
    // without them (a plugin's, say) can't be checked, so it isn't taken as clean.
    let posts = match files["posts"].as_array() {
        Some(p) if !p.is_empty() => p,
        _ => return Err(CamError::Shop(vec!["the CAM connector didn't say which posts the job reads".into()])),
    };
    if files["machines"].as_array().is_none_or(Vec::is_empty) {
        problems.push("the CAM connector didn't say which machine the job carries".into());
    }
    for p in posts {
        match (p["kind"].as_str(), p["path"].as_str(), p["name"].as_str()) {
            (Some("file"), Some(path), _) => {
                let pinned = match shop_twin(ws.root(), shop_dir, Path::new(path)) {
                    Some(twin) => {
                        let what = format!("{}'s post {path} is another computer's file, and this computer's copy", place(p));
                        let pin = shop_file(ws, shop_dir, &twin, &what, &mut check.warnings);
                        if let Ok(pin) = &pin {
                            check.repointed.push(Repoint { setup: p["setup"].as_str().map(str::to_string), from: path.to_string(), to: pin.path.clone() });
                        }
                        pin
                    }
                    None => shop_file(ws, shop_dir, Path::new(path), &format!("{}'s post", place(p)), &mut check.warnings),
                };
                match pinned {
                    Ok(pin) if check.posts.iter().any(|q| q.path.key() == pin.path.key()) => {}
                    Ok(pin) => check.posts.push(pin),
                    Err(e) => problems.push(e),
                }
            }
            (Some("named"), _, Some(name)) => problems.push(format!(
                "{} uses the CAM program's own post `{name}` (a file in its install folder, not a PDM shop file); choose the shop's post",
                place(p)
            )),
            (Some("builtin"), _, _) => problems.push(format!("{} has no post chosen, so the CAM program would use its built-in default; choose the shop's post", place(p))),
            _ => problems.push(format!("{}: a post the agent can't read: {p}", place(p))),
        }
    }
    for m in files["machines"].as_array().into_iter().flatten() {
        if m["embedded"] == true {
            check.machines.push(m["label"].as_str().unwrap_or("(no label)").to_string());
        } else {
            problems.push(format!("{} has no machine, so the CAM program would post for its default machine", place(m)));
        }
    }
    if problems.is_empty() { Ok(check) } else { Err(CamError::Shop(problems)) }
}

/// Check a job's shop files without posting (see [`post_job`]): its pinned model, and every post
/// it reads now. For a prompt that names what will be used.
pub fn check_job(
    ws: &Workspace,
    registry: &mut Registry,
    shop_dir: &ProjectPath,
    job: &ProjectPath,
    connector: Option<&str>,
) -> Result<ShopCheck, CamError> {
    may_do_cam(ws)?;
    check_pinned(ws.root(), job)?;
    let c = connector_for(registry, connector, Operation::CamPost)?;
    check_job_model(ws, c.as_mut(), job)?;
    job_shop(ws, c.as_mut(), shop_dir, job)
}

/// Ask the connector which posts the job reads now, and judge them.
fn job_shop(ws: &Workspace, c: &mut dyn Connector, shop_dir: &ProjectPath, job: &ProjectPath) -> Result<ShopCheck, CamError> {
    let id = c.info().id.clone();
    if !c.operations().contains(&Operation::CamJobFiles) {
        return Err(CamError::Shop(vec![format!("{id} can't say which posts the job reads (it has no cam_job_files), so they can't be checked")]));
    }
    let job_file = job.to_local(ws.root());
    let files = c.call(Operation::CamJobFiles, &json!({"job": job_file.display().to_string()})).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
    check_job_shop(ws, shop_dir, &files)
}

/// This computer's shop folder, for a connector: where it is here, and its PDM name.
fn shop_arg(root: &Path, dir: &ProjectPath) -> Value {
    json!({"folder": dir.to_local(root).display().to_string(), "dir": dir.as_str(), "root": root.display().to_string()})
}

/// The last part of a path from any computer, split at `/` and `\`.
fn file_name_of(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The files a connector re-pointed at build time, as shop warnings. The warnings name no local
/// folder, because records leave this computer: another computer's file shows by its file name,
/// and this computer's copy by its project path (or its file name, when it is outside the root).
fn repoint_warnings(root: &Path, result: &Value) -> Vec<String> {
    result["repointed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let what = r["what"].as_str()?;
            let from = file_name_of(r["from"].as_str()?);
            let to = r["to"].as_str()?;
            let to_shown = match ProjectPath::from_local(root, Path::new(to)) {
                Some(p) => p.to_string(),
                None => file_name_of(to).to_string(),
            };
            Some(format!("the template names another computer's file {from} as {what}, so the job uses this computer's copy {to_shown}"))
        })
        .collect()
}

/// The machine files a connector pointed the job at, each as a shop file: this computer's copy of
/// another computer's machine must be a current PDM shop file too.
fn check_repointed_machines(ws: &Workspace, shop_dir: &ProjectPath, id: &str, result: &Value, warnings: &mut Vec<String>) -> Result<(), CamError> {
    for r in result["repointed"].as_array().into_iter().flatten() {
        if r["what"].as_str() != Some("the machine") {
            continue;
        }
        let from = r["from"].as_str().unwrap_or("(not named)");
        let to = r["to"].as_str().ok_or_else(|| CamError::Shop(vec![format!("{id} pointed the machine at another file without saying which")]))?;
        let what = format!("the template's machine {from} is another computer's file, and this computer's copy");
        shop_file(ws, shop_dir, Path::new(to), &what, warnings).map_err(|e| CamError::Shop(vec![e]))?;
    }
    Ok(())
}

/// What [`post_job`] did.
#[derive(Debug, PartialEq)]
pub struct PostOutcome {
    pub out: PathBuf,
    pub record_id: String,
    pub connector: String,
    /// `None` when shop files weren't checked (no `shop_dir`).
    pub shop: Option<ShopCheck>,
}

/// Post a job to `out`: its pinned model must be the version it pins, and, with `shop_dir`, every
/// post it reads must be a current PDM shop file (asked of the connector now, since the job may
/// have been changed in a window). With `expected` (the posts a user allowed), anything else is
/// refused. The posts are hashed again afterwards; one that changed meanwhile makes the output
/// `*.not-verified`. The program is recorded with what wrote it.
pub fn post_job(
    ws: &Workspace,
    registry: &mut Registry,
    shop_dir: Option<&ProjectPath>,
    job: &ProjectPath,
    out: &Path,
    connector: Option<&str>,
    expected: Option<&[ShopPin]>,
) -> Result<PostOutcome, CamError> {
    may_do_cam(ws)?;
    let root = ws.root();
    check_pinned(root, job)?;
    let job_file = job.to_local(root);
    let c = connector_for(registry, connector, Operation::CamPost)?;
    let id = c.info().id.clone();
    check_job_model(ws, c.as_mut(), job)?;
    let mut shop = match shop_dir {
        None => None,
        Some(dir) => Some(job_shop(ws, c.as_mut(), dir, job)?),
    };
    let records = CamRecords::load(root)?;
    if let Some(sheet) = records.sheets.get(&job.key()).filter(|sheet| sheet.built["stage"].is_number()) {
        // The build checked its post against the shop folder, so the post here must be that one.
        // A build that checked none (no shop folder) has nothing to compare; a post without the
        // shop folder can't be checked at all, and says so instead of claiming a change.
        match shop.as_ref() {
            Some(check) if !sheet.posts.is_empty() && check.posts != sheet.posts => {
                return Err(CamError::Shop(vec![format!("the post for router job {job} changed after build; rebuild the three programs together")]));
            }
            None if !sheet.posts.is_empty() => {
                return Err(CamError::Shop(vec![format!("the router job {job} was built with its post checked against the shop folder; post it with the shop folder (shop_dir) so its post can be checked again")]));
            }
            _ => {}
        }
        if out.exists() {
            return Err(CamError::NotAllowed(format!("{} already exists; move it before posting the router program again", out.display())));
        }
    }
    if let Some(allowed) = expected {
        let now = shop.as_ref().map(|s| s.posts.as_slice()).unwrap_or_default();
        if now != allowed {
            let list = |pins: &[ShopPin]| if pins.is_empty() { "none checked".to_string() } else { pins.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ") };
            return Err(CamError::Shop(vec![format!("the posts changed after they were allowed: allowed {}, now {}", list(allowed), list(now))]));
        }
    }
    // A post another computer names stands in as this computer's copy, for this run only.
    let cps = match shop.as_mut().filter(|s| !s.repointed.is_empty()) {
        None => None,
        Some(check) => {
            if check.posts.len() != 1 {
                let list = check.posts.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
                let from = &check.repointed[0].from;
                return Err(CamError::Shop(vec![format!(
                    "the job posts with more than one post ({list}), and {from} is another computer's file. This computer's copy can only stand in when the whole job posts with one post"
                )]));
            }
            for r in &check.repointed {
                check.warnings.push(format!("the job names another computer's file {}, so it was posted with this computer's copy {}", file_name_of(&r.from), check.posts[0]));
            }
            Some(check.posts[0].path.to_local(root))
        }
    };
    let mut args = json!({"job": job_file.display().to_string(), "out": out.display().to_string()});
    if let Some(cps) = &cps {
        args["cps"] = json!(cps.display().to_string());
    }
    let answer = c.call(Operation::CamPost, &args).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
    let posted = answer["posted"].as_str().map(PathBuf::from).unwrap_or_else(|| out.to_path_buf());
    if let Some(check) = &shop {
        let changed: Vec<String> = check
            .posts
            .iter()
            .filter(|p| sha256_file(&p.path.to_local(root)).map(|(s, _)| s).ok().as_deref() != Some(p.sha256.as_str()))
            .map(|p| p.path.to_string())
            .collect();
        if !changed.is_empty() {
            let renamed = PathBuf::from(format!("{}.not-verified", posted.display()));
            let kept = if std::fs::rename(&posted, &renamed).is_ok() { format!("; the output was renamed {}", renamed.display()) } else { String::new() };
            return Err(CamError::Shop(vec![format!("{} changed while the program was written{kept}", changed.join(", "))]));
        }
    }
    let program = read_file(&posted)?;
    let mut records = CamRecords::load(root)?;
    let pinned = records.jobs.get(&job.key()).cloned();
    let sheet = records.sheets.get(&job.key()).cloned();
    let number = pinned.as_ref().map(|j| j.number);
    let record = CamRecord {
        id: CamRecord::new_id(),
        event: CamEvent::Posted { program: program_name(root, &posted), sha256: sha256_bytes(&program), size: program.len() as u64,
            router_sheet: sheet.as_ref().and_then(|job| serde_json::from_value(job.built["router_sheet"].clone()).ok()),
        },
        job: job.clone(),
        piece: pinned
            .as_ref()
            .map(|j| CamPieceRef { item: j.item.clone(), version: j.version.clone(), sha256: j.version_digest().to_string() })
            .or_else(|| sheet.as_ref().and_then(SheetJob::piece_ref)),
        posts: shop.as_ref().map(|s| s.posts.iter().map(file_ref).collect()).unwrap_or_default(),
        machines: shop.as_ref().map(|s| machine_labels(root, &s.machines)).unwrap_or_default(),
        connector: id.clone(),
        connector_version: pinned
            .as_ref()
            .map(|j| connector_version(&j.built))
            .or_else(|| sheet.as_ref().map(|j| connector_version(&j.built)))
            .unwrap_or_default(),
        shop_checked: shop.is_some(),
        warnings: shop.as_ref().map(|s| s.warnings.clone()).unwrap_or_default(),
        workstation: ws.holder().host.clone(),
        at: now_secs(),
    };
    let record_id = record.id.clone();
    records.queue(root, record, Some(&program))?;
    records.posted.push(Posted {
        job: job.clone(),
        out: posted.display().to_string(),
        at: now_secs(),
        number,
        connector: id.clone(),
        shop_checked: shop.is_some(),
        posts: shop.as_ref().map(|s| s.posts.clone()).unwrap_or_default(),
        machines: shop.as_ref().map(|s| s.machines.clone()).unwrap_or_default(),
        warnings: shop.as_ref().map(|s| s.warnings.clone()).unwrap_or_default(),
    });
    let over = records.posted.len().saturating_sub(MAX_POSTED);
    records.posted.drain(..over);
    records.save(root)?;
    Ok(PostOutcome { out: posted, record_id, connector: id, shop })
}

/// The job's shop pins that have newer versions on the server now (template, posts), as lines.
/// Nothing when the server can't be asked.
pub fn shop_news(ws: &Workspace, job: &CamJob) -> Vec<String> {
    shop_news_of(ws, job.template.as_ref(), &job.posts)
}

/// [`shop_news`] for any job's template and posts (a sheet job's too).
pub fn shop_news_of(ws: &Workspace, template: Option<&ShopPin>, posts: &[ShopPin]) -> Vec<String> {
    template
        .into_iter()
        .map(|t| ("template", t))
        .chain(posts.iter().map(|p| ("post", p)))
        .filter_map(|(what, pin)| match ws.server().item(&pin.item) {
            Ok(item) if item.current.number != pin.number => Some(format!("{what} {} is at version {} (built with {})", pin.path, item.current.number, pin.number)),
            _ => None,
        })
        .collect()
}

/// Where a piece's job and pinned copy go: `(job, model)`. `job_extension` is the CAM program's
/// project extension (`camproj`).
pub fn job_paths(jobs_dir: &ProjectPath, piece: &ProjectPath, job_extension: &str) -> Result<(ProjectPath, ProjectPath), String> {
    let without_ext = match piece.as_str().rfind('.') {
        Some(i) if i > piece.as_str().rfind('/').map_or(0, |s| s + 1) => &piece.as_str()[..i],
        _ => piece.as_str(),
    };
    let folder = format!("{}/{without_ext}", jobs_dir.as_str());
    let job = ProjectPath::new(&format!("{folder}/{}.{job_extension}", piece.stem()))?;
    let model = ProjectPath::new(&format!("{folder}/model/{}", piece.file_name()))?;
    Ok((job, model))
}

/// What a push did.
#[derive(Debug, PartialEq)]
pub struct CamPush {
    pub job: PathBuf,
    /// The file the CAM program links to. For a STEP job it is the STEP copy.
    pub model: PathBuf,
    pub number: u32,
    pub connector: String,
    pub result: Value,
    /// When the CAM program refused the pinned copy and the job uses a STEP copy: what happened.
    pub step_copy: Option<StepCopy>,
    /// When the agent could not measure the design's bodies: the note that the placement check did not run.
    pub place_note: Option<String>,
    /// When the design program rebuilt the design with another shape than the bodies saved in it: the note.
    pub rebuilt: Option<String>,
}

/// A STEP job's answer: the pinned copy, the CAM program's words, and the note.
#[derive(Debug, PartialEq)]
pub struct StepCopy {
    /// The pinned copy of the checked-in design, which the STEP copy was exported from.
    pub pinned: PathBuf,
    /// The CAM program's words when it refused the pinned copy.
    pub refused: String,
    /// [`step_note`].
    pub note: String,
}

/// The note a STEP job's answer and its built and refreshed records carry.
pub fn step_note(connector: &str, reason: &str) -> String {
    format!("{connector} could not read the design itself ({reason}), so the job uses a STEP copy that the agent exported from the pinned copy. The job has no SolidCraft face names.")
}

/// The STEP copy's place beside a pinned copy: `<folder>/<stem>.step`.
fn step_path(pinned: &ProjectPath) -> Result<ProjectPath, String> {
    let (folder, _) = pinned.as_str().rsplit_once('/').ok_or_else(|| format!("{pinned} has no folder"))?;
    ProjectPath::new(&format!("{folder}/{}.step", pinned.stem()))
}

/// Make a STEP copy of a design: write `design` (its bytes) as `file_name` into a new temp folder under
/// the state folder, export it there to `<stem>.step` with a connector that handles that extension and
/// offers `export`, and read the copy. The temp folder is removed again, also after a failure.
fn step_copy(root: &Path, registry: &mut Registry, design: &[u8], file_name: &str) -> Result<Vec<u8>, String> {
    let ext = extension_of(Path::new(file_name)).unwrap_or_default();
    let exporter = registry
        .iter_mut()
        .find_map(|c| (c.info().extensions.contains(&ext) && c.operations().contains(&Operation::Export)).then(|| c.info().id.clone()))
        .ok_or_else(|| format!("no connector here exports .{ext} files to STEP: set up the SolidCraft connector"))?;
    let tmp = root.join(STATE_DIR).join(STEP_DIR).join(CamRecord::new_id());
    let stem = Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let made = (|| -> Result<Vec<u8>, String> {
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let source = tmp.join(file_name);
        std::fs::write(&source, design).map_err(|e| e.to_string())?;
        let target = tmp.join(format!("{stem}.step"));
        let c = registry.by_id(&exporter).ok_or_else(|| format!("no connector `{exporter}`"))?;
        c.export(&source, &target, "step").map_err(|e| format!("{exporter}: {e}"))?;
        std::fs::read(&target).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    made
}

/// The connector with this id, or the error that it is not set up.
fn connector_by_id<'r>(registry: &'r mut Registry, id: &str) -> Result<&'r mut Box<dyn Connector>, CamError> {
    registry.by_id(id).ok_or_else(|| CamError::NoCamConnector(format!("no connector `{id}`")))
}

/// Pin the piece's current checked-in version into its job folder and have a CAM connector build
/// the job there. `connector` picks one by id; otherwise the first that offers `cam_build_job`.
/// With `shop_dir`, the template the connector built from and the posts the new job reads must be
/// current PDM shop files; otherwise the new job and its pinned copy are removed again.
/// When the CAM program refuses a `.sc` pinned copy at "import model", the agent exports a STEP copy
/// with the connector that exports `.sc` files and builds again with it. The job then links the STEP
/// copy, and keeps the pinned `.sc` beside it. The build checks that the model is where the design puts
/// it ([`crate::place`]): a refusal at "check model place" saves nothing and never starts the STEP copy.
/// A design with a rebuilt body that the `rebuilt_bodies` setting refuses gets no job, and its pinned copy is removed.
pub fn push_to_cam(
    ws: &Workspace,
    registry: &mut Registry,
    jobs_dir: &ProjectPath,
    piece: &ProjectPath,
    connector: Option<&str>,
    shop_dir: Option<&ProjectPath>,
) -> Result<CamPush, CamError> {
    may_do_cam(ws)?;
    let server = ws.server();
    let item = server.find(piece)?.ok_or_else(|| CamError::NotInPdm(piece.clone()))?;
    let mut records = CamRecords::load(ws.root())?;

    // Only the id is kept: the registry is needed again for the STEP export.
    let id = match connector {
        Some(id) => id.to_string(),
        None => registry
            .iter_mut()
            .find_map(|c| c.operations().contains(&Operation::CamBuildJob).then(|| c.info().id.clone()))
            .ok_or_else(|| CamError::NoCamConnector("none offers cam_build_job".into()))?,
    };
    let ext = connector_by_id(registry, &id)?.info().extensions.first().cloned().unwrap_or_else(|| "camproj".into());
    let (job, model) = job_paths(jobs_dir, piece, &ext).map_err(CamError::Io)?;
    let job_file = job.to_local(ws.root());
    if job_file.exists() || records.jobs.contains_key(&job.key()) {
        return Err(CamError::JobExists(job));
    }

    // The checked-in version, from the server: never the working copy.
    let bytes = server.download(&item.current.id)?;
    let sha = sha256_bytes(&bytes);
    if sha != item.current.sha256 {
        return Err(ServerError::HashMismatch { expected: item.current.sha256.clone(), actual: sha }.into());
    }
    let model_file = model.to_local(ws.root());
    replace_file(&model_file, &bytes, true)?;

    let mut args = json!({
        "model": model_file.display().to_string(),
        "job": job_file.display().to_string(),
    });
    if let Some(dir) = shop_dir {
        args["shop"] = shop_arg(ws.root(), dir);
    }
    // The placement check of the pinned copy ([`crate::place`]). The STEP try gets the same argument.
    let mut place_note = None;
    let Planned { expect, rebuilt } = plan_for(registry, &model_file, piece.as_str());
    match expect {
        Expect::Check(v) => args["expect_bounds"] = v,
        Expect::NotRun(note) => place_note = Some(note),
        Expect::Skip => {}
        Expect::Refuse(note) => {
            // No job is built from this version: take the pinned copy away again.
            let _ = set_read_only(&model_file, false);
            let _ = std::fs::remove_file(&model_file);
            return Err(CamError::Rebuilt(note));
        }
    }
    // The first try links the pinned copy. Only a `.sc` refused at "import model" gets a STEP copy.
    let first = connector_by_id(registry, &id)?.call(Operation::CamBuildJob, &args);
    let (linked, linked_sha, copy_info, result) = match first {
        Ok(result) => (model.clone(), sha.clone(), None, result),
        Err(ConnectorError::StepFailed { step, error }) if step == IMPORT_MODEL_STEP && extension_of(&model_file).as_deref() == Some("sc") => {
            let refused = format!("{id}: the build stopped at {step}: {error}");
            // Nothing of the first try may stay: its job file would block the second build.
            match std::fs::remove_file(&job_file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(CamError::Io(file_error(e, "remove", &job_file).to_string())),
            }
            let step_model = step_path(&model).map_err(CamError::Io)?;
            let step_file = step_model.to_local(ws.root());
            let made = (|| -> Result<(Value, Vec<u8>), String> {
                let copy = step_copy(ws.root(), registry, &bytes, piece.file_name())?;
                replace_file(&step_file, &copy, true).map_err(|e| e.to_string())?;
                let mut step_args = args.clone();
                step_args["model"] = json!(step_file.display().to_string());
                let c = connector_by_id(registry, &id).map_err(|e| e.to_string())?;
                let result = c.call(Operation::CamBuildJob, &step_args).map_err(|e| e.to_string())?;
                Ok((result, copy))
            })();
            match made {
                Ok((result, copy)) => {
                    let info = StepCopy { pinned: model_file.clone(), refused: error.clone(), note: step_note(&id, &error) };
                    (step_model, sha256_bytes(&copy), Some(info), result)
                }
                Err(failed) => {
                    let _ = std::fs::remove_file(&job_file);
                    let _ = set_read_only(&step_file, false);
                    let _ = std::fs::remove_file(&step_file);
                    return Err(CamError::StepFallback { refused, failed });
                }
            }
        }
        Err(e) => return Err(CamError::Connector(format!("{id}: {e}"))),
    };
    let linked_file = linked.to_local(ws.root());
    let (template, posts, machines, mut shop_warnings) = match shop_dir {
        None => (None, Vec::new(), Vec::new(), Vec::new()),
        Some(dir) => {
            let mut warnings = Vec::new();
            let checked = (|| -> Result<(ShopPin, ShopCheck), CamError> {
                let template = result["template"].as_str().ok_or_else(|| CamError::Shop(vec![format!("{id} didn't say which template it built from")]))?;
                let pin = shop_file(ws, dir, Path::new(template), "the template", &mut warnings).map_err(|e| CamError::Shop(vec![e]))?;
                check_repointed_machines(ws, dir, &id, &result, &mut warnings)?;
                let c = connector_by_id(registry, &id)?;
                if !c.operations().contains(&Operation::CamJobFiles) {
                    return Err(CamError::Shop(vec![format!("{id} can't say which posts the job reads (it has no cam_job_files)")]));
                }
                let files = c.call(Operation::CamJobFiles, &json!({"job": job_file.display().to_string()})).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
                Ok((pin, check_job_shop(ws, dir, &files)?))
            })();
            match checked {
                Ok((pin, check)) => {
                    warnings.extend(check.warnings);
                    warnings.extend(repoint_warnings(ws.root(), &result));
                    (Some(pin), check.posts, check.machines, warnings)
                }
                Err(e) => {
                    // Built moments ago by the agent, never over anything: take it away again.
                    let _ = std::fs::remove_file(&job_file);
                    let _ = set_read_only(&model_file, false);
                    let _ = std::fs::remove_file(&model_file);
                    let _ = set_read_only(&linked_file, false);
                    let _ = std::fs::remove_file(&linked_file);
                    // And the folders made for them, when nothing else is in them.
                    for dir in [model_file.parent(), job_file.parent()].into_iter().flatten() {
                        let _ = std::fs::remove_dir(dir);
                    }
                    return Err(e);
                }
            }
        }
    };

    records.jobs.insert(
        job.key(),
        CamJob {
            job: job.clone(),
            piece: piece.clone(),
            item: item.id.clone(),
            version: item.current.id.clone(),
            number: item.current.number,
            model: linked.clone(),
            model_sha256: linked_sha,
            connector: id.clone(),
            built: result.clone(),
            at: now_secs(),
            template: template.clone(),
            posts: posts.clone(),
            machines: machines.clone(),
            version_sha256: item.current.sha256.clone(),
            pinned: copy_info.as_ref().map(|_| model.clone()),
            step_reason: copy_info.as_ref().map(|s| s.refused.clone()),
        },
    );
    if let Some(info) = &copy_info {
        shop_warnings.push(step_note(&id, &info.refused));
    }
    if let Some(note) = &place_note {
        shop_warnings.push(note.clone());
    }
    if let Some(note) = &rebuilt {
        shop_warnings.push(note.clone());
    }
    let record = CamRecord {
        id: CamRecord::new_id(),
        event: CamEvent::Built { template: template.as_ref().map(file_ref) },
        job: job.clone(),
        piece: Some(CamPieceRef { item: item.id.clone(), version: item.current.id.clone(), sha256: item.current.sha256.clone() }),
        posts: posts.iter().map(file_ref).collect(),
        machines: machine_labels(ws.root(), &machines),
        connector: id.clone(),
        connector_version: connector_version(&result),
        shop_checked: shop_dir.is_some(),
        warnings: shop_warnings,
        workstation: ws.holder().host.clone(),
        at: now_secs(),
    };
    records.queue(ws.root(), record, None)?;
    records.save(ws.root())?;
    Ok(CamPush { job: job_file, model: linked_file, number: item.current.number, connector: id, result, step_copy: copy_info, place_note, rebuilt })
}

/// Router job suffixes in run order.
pub const ROUTER_STAGES: [&str; 3] = ["1-mount", "2-inside", "3-outside"];

pub fn router_job_paths(base: &Path) -> Option<[PathBuf; 3]> {
    let stem = base.file_stem()?.to_str()?;
    Some(ROUTER_STAGES.map(|stage| base.with_file_name(format!("{stem}-{stage}.camproj"))))
}

/// What [`push_sheet_to_cam`] did.
#[derive(Debug)]
pub struct SheetPush {
    pub job: PathBuf,
    pub connector: String,
    /// The connector's answer: operations, template, CAM program version.
    pub result: Value,
    /// The sheet's PDM version, when it is checked in and the file is that version.
    pub sheet_number: Option<u32>,
    /// The router setup sheet written beside the sheet DXF and checked in: its name and version.
    /// `None` for a single job, which has no setup sheet.
    pub setup_sheet_file: Option<Value>,
}

/// Build a sheet job from a plan (`{sheet, operations}`; the dxf and job are given here) with the
/// first connector that offers `cam_build_sheet_job`. The job goes in `jobs_dir`, never over one
/// that is there. A router build (`mode: "router_3_stage"`) writes one job per stage the plan uses
/// (a stage with no contours is skipped), the setup sheet beside the sheet DXF, and checks the
/// setup sheet in before the job records are saved: if any of it fails, the jobs are taken back and
/// the build can be run again. With `shop_dir`, the template and the posts the new job reads must be
/// current PDM shop files, as for a piece job; otherwise the new job is removed again. The sheet's
/// hash is kept, so a program is never posted from a job whose sheet was replaced
/// ([`check_pinned`]).
pub fn push_sheet_to_cam(
    ws: &mut Workspace,
    registry: &mut Registry,
    jobs_dir: &ProjectPath,
    sheet: &ProjectPath,
    job: &ProjectPath,
    mut plan: Value,
    shop_dir: Option<&ProjectPath>,
) -> Result<SheetPush, CamError> {
    may_do_cam(ws)?;
    if !job.key().starts_with(&format!("{}/", jobs_dir.key())) || !job.key().ends_with(".camproj") {
        return Err(CamError::Io(format!("the job must be a .camproj in the CAM jobs folder {jobs_dir}, not {job}")));
    }
    if !plan.is_object() {
        return Err(CamError::Io("the plan must be an object: {sheet, operations}".into()));
    }
    let mut records = CamRecords::load(ws.root())?;
    let job_file = job.to_local(ws.root());
    let router = plan["mode"] == "router_3_stage";
    let jobs: Vec<ProjectPath> = if router {
        let paths = router_job_paths(Path::new(job.as_str())).ok_or_else(|| CamError::Io(format!("invalid job path {job}")))?;
        paths.iter().map(|path| ProjectPath::new(&path.to_string_lossy()).map_err(CamError::Io)).collect::<Result<_, _>>()?
    } else {
        vec![job.clone()]
    };
    for job in &jobs {
        if job.to_local(ws.root()).exists() || records.jobs.contains_key(&job.key()) || records.sheets.contains_key(&job.key()) {
            return Err(CamError::JobExists(job.clone()));
        }
    }
    let sheet_file = sheet.to_local(ws.root());
    let (sha, _) = crate::hash::sha256_file(&sheet_file).map_err(|e| CamError::Io(format!("{sheet}: {e}")))?;
    // The sheet's PDM version, only when this file is that version.
    let item = ws.server().find(sheet)?.filter(|i| i.current.sha256 == sha);
    if router && item.is_none() {
        return Err(CamError::NotAllowed(format!("router programs require the checked-in nest sheet {sheet}")));
    }

    let id = registry
        .iter_mut()
        .find_map(|c| c.operations().contains(&Operation::CamBuildSheetJob).then(|| c.info().id.clone()))
        .ok_or_else(|| CamError::NoCamConnector("none offers cam_build_sheet_job".into()))?;
    let c = registry.by_id(&id).ok_or_else(|| CamError::NoCamConnector(id.clone()))?;
    plan["dxf"] = json!(sheet_file.display().to_string());
    plan["job"] = json!(job_file.display().to_string());
    let mut args = json!({"plan": plan});
    if let Some(dir) = shop_dir {
        args["shop"] = shop_arg(ws.root(), dir);
    }
    let result = c.call(Operation::CamBuildSheetJob, &args).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
    let setup_sheet = router_setup_sheet_path(sheet, job)?;
    let save = (|| -> Result<Option<Value>, CamError> {
        let mut shared_posts = None;
        // A router build writes one program per stage the plan uses; the answer names each job
        // file, and each must be one of the files this call pre-checked.
        let programs: Vec<Value> = if router {
            let programs = result["programs"].as_array().cloned().unwrap_or_default();
            if programs.is_empty() {
                return Err(CamError::Connector(format!("{id} built no router programs")));
            }
            programs
        } else {
            vec![result.clone()]
        };
        for (index, stage_result) in programs.iter().enumerate() {
            let job = if router {
                let given = stage_result["job"].as_str().ok_or_else(|| CamError::Connector(format!("{id} did not say which job file it wrote")))?;
                jobs
                    .iter()
                    .find(|j| j.to_local(ws.root()) == Path::new(given))
                    .ok_or_else(|| CamError::Connector(format!("{id} wrote {given}, which is not one of the router job files")))?
                    .clone()
            } else {
                job.clone()
            };
            let job_file = job.to_local(ws.root());
            if router && (stage_result["stage"] != index + 1 || !job_file.is_file() || stage_result["job"].as_str().map(Path::new) != Some(job_file.as_path())) {
                return Err(CamError::Connector(format!("{id} did not build router program {} at {job}", index + 1)));
            }
            let stage_result = if router { stage_result } else { &result };
            if router && (stage_result["router_sheet"].is_null() || stage_result["sheet_dxf_sha256"].as_str() != Some(&sha)) {
                return Err(CamError::Io(format!("{sheet} needs its nest sidecar and must stay unchanged during the build")));
            }
            let (template, posts, machines, warnings) = match shop_dir {
                None => (None, Vec::new(), Vec::new(), Vec::new()),
                Some(dir) => {
                    let mut warnings = Vec::new();
                    let checked = (|| -> Result<(ShopPin, ShopCheck), CamError> {
                        let template = stage_result["template"].as_str().ok_or_else(|| CamError::Shop(vec![format!("{id} didn't say which template it built from")]))?;
                        let pin = shop_file(ws, dir, Path::new(template), "the template", &mut warnings).map_err(|e| CamError::Shop(vec![e]))?;
                        check_repointed_machines(ws, dir, &id, stage_result, &mut warnings)?;
                        if !c.operations().contains(&Operation::CamJobFiles) {
                            return Err(CamError::Shop(vec![format!("{id} can't say which posts the job reads (it has no cam_job_files)")]));
                        }
                        let files = c.call(Operation::CamJobFiles, &json!({"job": job_file.display().to_string()})).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
                        Ok((pin, check_job_shop(ws, dir, &files)?))
                    })();
                    let (pin, check) = checked?;
                    warnings.extend(check.warnings);
                    warnings.extend(repoint_warnings(ws.root(), stage_result));
                    (Some(pin), check.posts, check.machines, warnings)
                }
            };
            let record = SheetJob {
                job: job.clone(),
                sheet: sheet.clone(),
                sheet_sha256: sha.clone(),
                item: item.as_ref().map(|i| i.id.clone()),
                version: item.as_ref().map(|i| i.current.id.clone()),
                number: item.as_ref().map(|i| i.current.number),
                connector: id.clone(),
                built: stage_result.clone(),
                at: now_secs(),
                template: template.clone(),
                posts: posts.clone(),
                machines: machines.clone(),
            };
            let server_record = CamRecord {
                id: CamRecord::new_id(),
                event: CamEvent::Built { template: template.as_ref().map(file_ref) },
                job: job.clone(),
                piece: record.piece_ref(),
                posts: posts.iter().map(file_ref).collect(),
                machines: machine_labels(ws.root(), &machines),
                connector: id.clone(),
                connector_version: connector_version(stage_result),
                shop_checked: shop_dir.is_some(),
                warnings,
                workstation: ws.holder().host.clone(),
                at: now_secs(),
            };

            if shared_posts.as_ref().is_some_and(|shared| shared != &record.posts) {
                return Err(CamError::Shop(vec!["the router programs use different posts".into()]));
            }
            shared_posts = Some(record.posts.clone());
            records.sheets.insert(job.key(), record);
            records.queue(ws.root(), server_record, None)?;
        }
        // The setup sheet is written and checked in before the records are saved: if it can't be,
        // the jobs are taken back and the build can be run again.
        let setup_sheet_file = if router {
            let markdown = result["setup_sheet"].as_str().ok_or_else(|| CamError::Connector(format!("{id} built the router programs without a setup sheet")))?;
            Some(write_router_setup_sheet(ws, &setup_sheet, markdown)?)
        } else {
            None
        };
        records.save(ws.root())?;
        Ok(setup_sheet_file)
    })();
    let setup_sheet_file = match save {
        Ok(setup_sheet_file) => setup_sheet_file,
        Err(error) => {
            for job in &jobs {
                let _ = std::fs::remove_file(job.to_local(ws.root()));
            }
            return Err(error);
        }
    };
    let sheet_number = item.as_ref().map(|i| i.current.number);
    Ok(SheetPush { job: job_file, connector: id, result, sheet_number, setup_sheet_file })
}

/// The router setup sheet beside the sheet DXF: `<job stem>-setup.md` in the sheet's folder.
fn router_setup_sheet_path(sheet: &ProjectPath, job: &ProjectPath) -> Result<ProjectPath, CamError> {
    let name = format!("{}-setup.md", job.stem());
    let text = match sheet.as_str().rsplit_once('/') {
        Some((folder, _)) => format!("{folder}/{name}"),
        None => name,
    };
    ProjectPath::new(&text).map_err(CamError::Io)
}

/// Write the setup sheet and check it in as an item. On any failure the file is taken back, so the
/// build can be run again. The answer names it and its version.
fn write_router_setup_sheet(ws: &mut Workspace, path: &ProjectPath, markdown: &str) -> Result<Value, CamError> {
    use std::io::Write;

    let local = ws.local_path(path);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&local)
        .map_err(|e| CamError::Io(format!("{}: {e}", path.as_str())))?;
    let written = file.write_all(markdown.as_bytes());
    drop(file);
    let added = written
        .map_err(|e| CamError::Io(format!("{}: {e}", path.as_str())))
        .and_then(|()| ws.add(path).map_err(|e| CamError::Io(format!("{} could not be checked in: {e}", path.as_str()))));
    match added {
        Ok(item) => Ok(json!({"name": path.file_name(), "version_id": item.current.id})),
        Err(error) => {
            let _ = std::fs::remove_file(&local);
            Err(error)
        }
    }
}

/// Refuse a job whose pinned model isn't the checked-in version it pins any more (another file slid
/// in, edited, or gone). Jobs the agent has no record of can't be checked and pass.
pub fn check_pinned(root: &Path, job: &ProjectPath) -> Result<(), CamError> {
    let records = CamRecords::load(root)?;
    if let Some(sj) = records.sheets.get(&job.key()) {
        let now = crate::hash::sha256_file(&sj.sheet.to_local(root)).map(|(sha, _)| sha).ok();
        if let Some(expected) = sj.built["job_sha256"].as_str()
            && sha256_file(&job.to_local(root)).map(|(sha, _)| sha).ok().as_deref() != Some(expected)
        {
            return Err(CamError::NotAllowed(format!("router job {job} changed after build; rebuild the three programs together")));
        }
        return if now.as_deref() == Some(sj.sheet_sha256.as_str()) { Ok(()) } else { Err(CamError::SheetReplaced { sheet: sj.sheet.clone() }) };
    }
    let Some(j) = records.jobs.get(&job.key()) else { return Ok(()) };
    let now = crate::hash::sha256_file(&j.model.to_local(root)).map(|(sha, _)| sha).ok();
    if now.as_deref() == Some(j.model_sha256.as_str()) {
        Ok(())
    } else {
        Err(CamError::ModelReplaced { model: j.model.clone(), number: j.number })
    }
}

/// Refuse a piece job whose CAM program holds another copy of its model than the pinned version.
/// The CAM program keeps its own copy and imports it again only in its window. A sheet job, a job
/// the agent has no record of, and a connector that names no models are not checked.
fn check_job_model(ws: &Workspace, c: &mut dyn Connector, job: &ProjectPath) -> Result<(), CamError> {
    let records = CamRecords::load(ws.root())?;
    let Some(j) = records.jobs.get(&job.key()) else { return Ok(()) };
    if !c.operations().contains(&Operation::CamJobFiles) {
        return Ok(());
    }
    let id = c.info().id.clone();
    let files = c.call(Operation::CamJobFiles, &json!({"job": job.to_local(ws.root()).display().to_string()})).map_err(|e| CamError::Connector(format!("{id}: {e}")))?;
    let Some(models) = files["models"].as_array() else { return Ok(()) };
    let norm = |s: &str| s.replace('\\', "/").to_lowercase();
    let want = norm(&j.model.to_local(ws.root()).display().to_string());
    let linked = models.iter().find(|m| m["source"]["path"].as_str().map(norm).as_deref() == Some(want.as_str()));
    let Some(m) = linked else { return Err(CamError::ModelNotLinked { job: job.clone(), model: j.model.clone() }) };
    if m["source"]["sha256"].as_str() != Some(j.model_sha256.as_str()) {
        return Err(CamError::ModelNotImported { job: job.clone(), model: j.model.clone(), number: j.number });
    }
    Ok(())
}

/// Bring every job of `piece` to its current checked-in version: replace each outdated pinned copy,
/// and each one that isn't the version it pins any more (replaced, edited, gone), with the current
/// version (temp file, then rename), and record it. Returns the jobs that changed. For a STEP job it
/// also exports a new STEP copy when the version changed or the STEP copy was replaced. A failed export
/// changes no file and no record. A STEP job stays a STEP job: the refresh never tries the `.sc` again.
/// A `.sc` job whose new version the CAM program refuses becomes a STEP job in [`refresh_jobs`].
pub fn refresh_pinned(ws: &Workspace, registry: &mut Registry, piece: &ProjectPath) -> Result<Vec<ProjectPath>, CamError> {
    may_do_cam(ws)?;
    let server = ws.server();
    let item = server.find(piece)?.ok_or_else(|| CamError::NotInPdm(piece.clone()))?;
    let mut records = CamRecords::load(ws.root())?;
    let root = ws.root().to_path_buf();
    let file_sha = |p: &ProjectPath| sha256_file(&p.to_local(&root)).map(|(s, _)| s).ok();
    let stale: Vec<String> = records
        .jobs
        .values()
        .filter(|j| j.piece.key() == piece.key())
        .filter(|j| j.version != item.current.id || file_sha(&j.model).as_deref() != Some(j.model_sha256.as_str()) || (j.is_step() && file_sha(j.pinned_copy()).as_deref() != Some(j.version_digest())))
        .map(|j| j.job.key())
        .collect();
    if stale.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = server.download(&item.current.id)?;
    let sha = sha256_bytes(&bytes);
    if sha != item.current.sha256 {
        return Err(ServerError::HashMismatch { expected: item.current.sha256.clone(), actual: sha }.into());
    }
    // Every new STEP copy is made first, so a failed export changes no file.
    let mut copies: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for key in &stale {
        let j = &records.jobs[key];
        if !j.is_step() {
            continue;
        }
        let new_version = j.version != item.current.id;
        if new_version || file_sha(&j.model).as_deref() != Some(j.model_sha256.as_str()) {
            let copy = step_copy(ws.root(), registry, &bytes, j.pinned_copy().file_name()).map_err(|e| {
                CamError::Connector(format!("the STEP copy of {piece} version {} could not be made, so {} keeps version {}: {e}", item.current.number, j.job, j.number))
            })?;
            copies.insert(key.clone(), copy);
        }
    }
    let mut changed = Vec::new();
    for key in &stale {
        let Some(job) = records.jobs.get_mut(key) else { continue };
        replace_file(&job.pinned_copy().to_local(&root), &bytes, true)?;
        if let Some(copy) = copies.get(key) {
            replace_file(&job.model.to_local(&root), copy, true)?;
            job.model_sha256 = sha256_bytes(copy);
        } else if !job.is_step() {
            job.model_sha256 = item.current.sha256.clone();
        }
        job.version = item.current.id.clone();
        job.number = item.current.number;
        job.version_sha256 = item.current.sha256.clone();
        changed.push(job.job.clone());
    }
    let refreshed: Vec<CamRecord> = changed.iter().filter_map(|j| records.jobs.get(&j.key())).map(|job| refreshed_record(ws, job)).collect();
    for r in refreshed {
        records.queue(ws.root(), r, None)?;
    }
    if !changed.is_empty() {
        records.save(ws.root())?;
    }
    Ok(changed)
}

/// The Refreshed record of a job that the agent changed to its current version.
fn refreshed_record(ws: &Workspace, job: &CamJob) -> CamRecord {
    CamRecord {
        id: CamRecord::new_id(),
        event: CamEvent::Refreshed { template: job.template.as_ref().map(file_ref) },
        job: job.job.clone(),
        piece: Some(CamPieceRef { item: job.item.clone(), version: job.version.clone(), sha256: job.version_digest().to_string() }),
        posts: job.posts.iter().map(file_ref).collect(),
        machines: machine_labels(ws.root(), &job.machines),
        connector: job.connector.clone(),
        connector_version: connector_version(&job.built),
        shop_checked: job.template.is_some(),
        warnings: if job.is_step() { vec![step_note(&job.connector, job.step_reason.as_deref().unwrap_or(""))] } else { Vec::new() },
        workstation: ws.holder().host.clone(),
        at: now_secs(),
    }
}

/// What [`refresh_jobs`] did for one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobRefresh {
    pub job: ProjectPath,
    /// The pinned copy was replaced by the piece's current version in this run.
    pub pinned: bool,
    /// The CAM program imported the pinned copy into the job again.
    pub reimported: bool,
    /// Why the job's own copy could not be brought up to date, when it could not.
    pub note: Option<String>,
    /// When this run turned a `.sc` job into a STEP job, because the CAM program refused the new
    /// version: the note that its records carry.
    pub step_copy: Option<String>,
    /// When the agent could not measure the design's bodies: the note that the placement check did not run.
    pub place_note: Option<String>,
    /// When the design program rebuilt this version with another shape than the bodies saved in it: the note.
    pub rebuilt: Option<String>,
}

/// What the CAM program answered when asked to import a job's pinned copy again.
enum Asked {
    Answer(Result<Value, ConnectorError>),
    /// No connector, or one with no `cam_refresh_model`: the note for the job.
    Missing(String),
}

/// Bring every job of `piece` to its current checked-in version: replace each pinned copy that is
/// not that version ([`refresh_pinned`]), then have each job's CAM program import its pinned copy
/// again when the job holds another version. A job the CAM program can't update keeps a note, and a
/// post refuses it until it is updated. A `.sc` job whose new version the CAM program refuses at
/// "import model" becomes a STEP job ([`relink_to_step`]). A failure stays a note on that job, so the
/// other jobs of the piece still run. The model must be where the design puts it: a refusal at
/// "check model place" keeps the job's old copy ([`crate::place`]). A version with a rebuilt body that the
/// setting refuses is not imported at all, and the job keeps its old copy.
pub fn refresh_jobs(ws: &Workspace, registry: &mut Registry, piece: &ProjectPath) -> Result<Vec<JobRefresh>, CamError> {
    let changed = refresh_pinned(ws, registry, piece)?;
    let records = CamRecords::load(ws.root())?;
    let mut jobs: Vec<CamJob> = records.jobs.values().filter(|j| j.piece.key() == piece.key()).cloned().collect();
    jobs.sort_by_key(|j| j.job.key());
    let mut done = Vec::new();
    // The placement check of each version, measured once.
    let mut expects: BTreeMap<String, Planned> = BTreeMap::new();
    for j in jobs {
        let pinned = changed.iter().any(|c| c.key() == j.job.key());
        let job_file = j.job.to_local(ws.root());
        let mut place_note = None;
        let mut rebuilt = None;
        let (reimported, note, step_copy) = if !job_file.exists() {
            (false, Some(format!("{} isn't there", j.job)), None)
        } else {
            let plan = match expects.get(j.version_digest()) {
                Some(p) => p.clone(),
                None => {
                    let p = plan_for(registry, &j.pinned_copy().to_local(ws.root()), piece.as_str());
                    expects.insert(j.version_digest().to_string(), p.clone());
                    p
                }
            };
            let expect = &plan.expect;
            if let Expect::Refuse(note) = expect {
                // The setting refuses a rebuilt body: no CAM program is asked, and the job keeps its copy.
                done.push(JobRefresh { job: j.job.clone(), pinned, reimported: false, note: Some(note.clone()), step_copy: None, place_note: None, rebuilt: None });
                continue;
            }
            rebuilt = plan.rebuilt.clone();
            let check = match expect {
                Expect::Check(v) => Some(v.clone()),
                Expect::NotRun(note) => {
                    place_note = Some(note.clone());
                    None
                }
                Expect::Skip | Expect::Refuse(_) => None,
            };
            let mut args = json!({
                "job": job_file.display().to_string(),
                "model": j.model.to_local(ws.root()).display().to_string(),
                "sha256": j.model_sha256,
            });
            if let Some(v) = &check {
                args["expect_bounds"] = v.clone();
            }
            // The borrow of the registry ends with this match, so a STEP copy can use it below.
            let asked = match registry.by_id(&j.connector) {
                None => Asked::Missing(format!("no connector `{}` is set up, so the job keeps its old copy of the model: open the job in the CAM program and save it", j.connector)),
                Some(c) => {
                    if c.operations().contains(&Operation::CamRefreshModel) {
                        Asked::Answer(c.call(Operation::CamRefreshModel, &args))
                    } else {
                        Asked::Missing(format!("{} has no cam_refresh_model, so the job keeps its old copy of the model: open the job in the CAM program and save it", j.connector))
                    }
                }
            };
            match asked {
                Asked::Missing(note) => (false, Some(note), None),
                Asked::Answer(Ok(answer)) => (answer["refreshed"] == true, None, None),
                Asked::Answer(Err(ConnectorError::StepFailed { step, error }))
                    if step == IMPORT_MODEL_STEP && !j.is_step() && extension_of(&j.model.to_local(ws.root())).as_deref() == Some("sc") =>
                {
                    let refused = format!("{} could not import version {} of the design: {error}", j.connector, j.number);
                    match relink_to_step(ws, registry, &j, &error, check.as_ref()) {
                        Ok(note) => (true, None, Some(note)),
                        Err(failed) => (false, Some(CamError::StepFallback { refused, failed }.to_string()), None),
                    }
                }
                Asked::Answer(Err(ConnectorError::StepFailed { step, error })) if step == CHECK_PLACE_STEP => (
                    false,
                    Some(format!("{} did not put version {} of the design where the design puts it, so the job keeps its old copy of the model: {error}", j.connector, j.number)),
                    None,
                ),
                Asked::Answer(Err(ConnectorError::StepFailed { error, .. })) => {
                    (false, Some(format!("{} could not import version {} of the design: {error}", j.connector, j.number)), None)
                }
                Asked::Answer(Err(e)) => (false, Some(format!("{}: {e}", j.connector)), None),
            }
        };
        // The note matters only when the CAM program took the new version with no check.
        let place_note = place_note.filter(|_| reimported);
        done.push(JobRefresh { job: j.job.clone(), pinned, reimported, note, step_copy, place_note, rebuilt });
    }
    Ok(done)
}

/// Turn a `.sc` job into a STEP job after the CAM program refused to import its pinned version
/// (`reason`): export a STEP copy of the pinned copy, have the CAM program link the job's model to
/// it, and record the job as a STEP job with a Refreshed record that carries the STEP note.
/// Returns the note. After a failure the job file, the record and the folder are as they were.
fn relink_to_step(ws: &Workspace, registry: &mut Registry, j: &CamJob, reason: &str, expect: Option<&Value>) -> Result<String, String> {
    let root = ws.root();
    let pinned = j.model.to_local(root);
    let bytes = std::fs::read(&pinned).map_err(|e| format!("{}: {e}", j.model))?;
    if sha256_bytes(&bytes) != j.version_digest() {
        return Err(format!("{} isn't the version the agent pins", j.model));
    }
    let version_sha = j.version_digest().to_string();
    let step_model = step_path(&j.model)?;
    let step_file = step_model.to_local(root);
    let job_file = j.job.to_local(root);
    let copy = step_copy(root, registry, &bytes, j.model.file_name())?;
    let job_bytes = std::fs::read(&job_file).map_err(|e| format!("{}: {e}", j.job))?;
    let made = (|| -> Result<String, String> {
        replace_file(&step_file, &copy, true).map_err(|e| e.to_string())?;
        let step_sha = sha256_bytes(&copy);
        let c = connector_by_id(registry, &j.connector).map_err(|e| e.to_string())?;
        let mut relink = json!({
            "job": job_file.display().to_string(),
            "model": step_file.display().to_string(),
            "sha256": step_sha,
            "linked": pinned.display().to_string(),
        });
        if let Some(v) = expect {
            relink["expect_bounds"] = v.clone();
        }
        c.call(Operation::CamRefreshModel, &relink).map_err(|e| format!("{}: {e}", j.connector))?;
        let mut records = CamRecords::load(root).map_err(|e| e.to_string())?;
        let job = records.jobs.get_mut(&j.job.key()).ok_or_else(|| format!("the agent has no record of {}", j.job))?;
        job.version_sha256 = version_sha.clone();
        job.pinned = Some(j.model.clone());
        job.model = step_model.clone();
        job.model_sha256 = step_sha;
        job.step_reason = Some(reason.to_string());
        let changed = job.clone();
        records.queue(root, refreshed_record(ws, &changed), None).map_err(|e| e.to_string())?;
        records.save(root).map_err(|e| e.to_string())?;
        Ok(step_note(&j.connector, reason))
    })();
    match made {
        Ok(note) => Ok(note),
        Err(e) => {
            let _ = replace_file(&job_file, &job_bytes, false);
            let _ = set_read_only(&step_file, false);
            let _ = std::fs::remove_file(&step_file);
            Err(e)
        }
    }
}

/// A record waiting for the server. A record the server refused stays, marked, and isn't sent
/// again (the refusal is shown by `cam-jobs`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outgoing {
    pub record: CamRecord,
    #[serde(default)]
    pub refused: Option<String>,
}

/// What sending the waiting records did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CamSend {
    pub sent: usize,
    /// Still waiting (the server couldn't be reached, refused the sign-in, or has no route for it).
    pub waiting: usize,
    /// Why they wait, when they do.
    pub why: Option<String>,
    /// Refused by the server this time: record id and reason.
    pub refused: Vec<(String, String)>,
}

impl CamSend {
    /// One line for a person, or none when there was nothing to send.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.sent > 0 {
            parts.push(format!("{} CAM record(s) sent to the server", self.sent));
        }
        if self.waiting > 0 {
            parts.push(format!("{} CAM record(s) wait for the server ({})", self.waiting, self.why.as_deref().unwrap_or("not sent yet")));
        }
        for (id, why) in &self.refused {
            parts.push(format!("the server refused CAM record {id}: {why}"));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

/// Where a waiting program's copy is kept: exactly the bytes posted, until the server has them.
fn program_copy(root: &Path, id: &str) -> PathBuf {
    root.join(STATE_DIR).join(OUTBOX_DIR).join(format!("{id}.program"))
}

impl CamRecords {
    /// Queue a record for the server; a posted program's bytes are copied aside first.
    fn queue(&mut self, root: &Path, record: CamRecord, program: Option<&[u8]>) -> std::io::Result<()> {
        if let Some(bytes) = program {
            let copy = program_copy(root, &record.id);
            if let Some(dir) = copy.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&copy, bytes)?;
        }
        self.outbox.push(Outgoing { record, refused: None });
        Ok(())
    }

    /// Records not sent yet (refused ones aside).
    pub fn waiting(&self) -> usize {
        self.outbox.iter().filter(|o| o.refused.is_none()).count()
    }
}

/// Send the waiting CAM records to the server, oldest first. Stops at the first one the server
/// can't take now (unreachable, sign-in refused): it and the rest wait for the next try. A record
/// the server has no route for (an older server) stays unmarked and waits, and the next ones still
/// go. A record the server refuses is marked and kept (never sent again); its program copy stays.
pub fn send_cam_records(ws: &Workspace) -> Result<CamSend, CamError> {
    let root = ws.root();
    let mut records = CamRecords::load(root)?;
    let mut out = CamSend::default();
    let mut changed = false;
    let mut i = 0;
    while i < records.outbox.len() {
        if records.outbox[i].refused.is_some() {
            i += 1;
            continue;
        }
        let record = records.outbox[i].record.clone();
        let program = match &record.event {
            CamEvent::Posted { .. } => match std::fs::read(program_copy(root, &record.id)) {
                Ok(b) => Some(b),
                Err(e) => {
                    records.outbox[i].refused = Some(format!("its program copy can't be read: {e}"));
                    out.refused.push((record.id.clone(), format!("its program copy can't be read: {e}")));
                    changed = true;
                    i += 1;
                    continue;
                }
            },
            _ => None,
        };
        match ws.server().record_cam(&record, program.as_deref()) {
            Ok(_) => {
                records.outbox.remove(i);
                let _ = std::fs::remove_file(program_copy(root, &record.id));
                out.sent += 1;
                changed = true;
            }
            Err(e @ (ServerError::Unavailable(_) | ServerError::SignInRefused)) => {
                out.why = Some(e.to_string());
                break;
            }
            Err(e @ ServerError::NoRoute(_)) => {
                if out.why.is_none() {
                    out.why = Some(e.to_string());
                }
                i += 1;
            }
            Err(e) => {
                records.outbox[i].refused = Some(e.to_string());
                out.refused.push((record.id.clone(), e.to_string()));
                changed = true;
                i += 1;
            }
        }
    }
    out.waiting = records.waiting();
    if changed {
        records.save(root)?;
    }
    Ok(out)
}

/// The version string a connector reported when it built a job (CamCraft: `camcraft`).
fn connector_version(built: &Value) -> String {
    ["version", "camcraft"].iter().find_map(|k| built[*k].as_str()).unwrap_or_default().to_string()
}

fn file_ref(pin: &ShopPin) -> CamFileRef {
    CamFileRef { item: pin.item.clone(), number: pin.number, sha256: pin.sha256.clone() }
}

/// Machine labels as the server keeps them: a label that is a full path (CamCraft's is the `.mch`
/// it came from) becomes a path in the local root, or only the file name, like a program's path.
/// A Windows drive path is a full path on every platform, because jobs and shop files come from
/// Windows PCs. Off Windows it keeps only its file name, as it does on Windows outside the root.
fn machine_labels(root: &Path, labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .map(|l| {
            if Path::new(l).is_absolute() {
                program_name(root, Path::new(l))
            } else if is_drive_path(l) {
                l.rsplit(['/', '\\']).next().unwrap_or_default().to_string()
            } else {
                l.clone()
            }
        })
        .collect()
}

/// A Windows drive path, such as `C:/Shop/router.mch` or `C:\Shop\router.mch`.
fn is_drive_path(text: &str) -> bool {
    matches!(text.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

/// Where a program was written, as the server keeps it: a path in the local root, or only the
/// file name when it was written elsewhere (never a full path from this computer).
fn program_name(root: &Path, posted: &Path) -> String {
    match posted.strip_prefix(root) {
        Ok(rel) => rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/"),
        Err(_) => posted.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    }
}

/// Building, re-pinning and posting CAM jobs are the PE's (editors): decided 2026-11-25, shop-floor
/// staff are viewers who pull released programs. Refused before anything happens. A server with no
/// accounts (development) restricts nothing.
pub fn may_do_cam(ws: &Workspace) -> Result<(), CamError> {
    match ws.server().role().as_deref() {
        None | Some("editor" | "admin") => Ok(()),
        Some(role) => Err(CamError::NotAllowed(format!(
            "building and posting CAM jobs is for editors (the PE); this account is a {role}: pull released programs with `cam-programs` and `cam-pull` (or pdm_cam_programs and pdm_cam_pull)"
        ))),
    }
}

/// Types that a program name may not take. The agent keeps models, CAM jobs, sheets and nest files
/// under these types, so a program must not overwrite one.
pub const REFUSED_PROGRAM_EXTENSIONS: [&str; 7] = ["sc", "step", "stp", "camproj", "dxf", "nest", "json"];

/// Why a program name is refused by its type, or `None`. With `expected` (the configuration's
/// `program_extension`), a name with any other type is refused too.
pub fn refused_program_extension(name: &str, expected: Option<&str>) -> Option<String> {
    // A name with no type has an empty one: it passes the list, but not a configured type.
    let ext = name.trim().rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    if REFUSED_PROGRAM_EXTENSIONS.contains(&ext.as_str()) {
        return Some(format!("`out` {name} has the type .{ext}, which the agent keeps for models, CAM jobs, sheets and nests, so a program can't take it"));
    }
    let expected = expected?.trim().trim_start_matches('.').to_ascii_lowercase();
    (!expected.is_empty() && ext != expected).then(|| format!("`out` {name} must have the type .{expected}, the program_extension of this PC's configuration"))
}

#[cfg(test)]
mod program_name_tests {
    use super::refused_program_extension;

    #[test]
    fn a_configured_program_type_refuses_other_types_and_no_type() {
        assert!(refused_program_extension("Box.sbp", Some("sbp")).is_none());
        assert!(refused_program_extension("Box.SBP", Some(".sbp")).is_none());
        assert!(refused_program_extension("Box.nc", Some("sbp")).is_some());
        assert!(refused_program_extension("Box", Some("sbp")).is_some());
        assert!(refused_program_extension("Box", None).is_none());
        assert!(refused_program_extension("Box.sc", None).is_some());
    }
}

/// A pulled program's file name in the floor folder: a plain file name with its type, at most 120
/// characters, not hidden. Used for the name a record carries and for a name an MCP client gives,
/// so neither can point outside the floor folder.
pub fn plain_program_name(name: &str) -> Result<&str, CamError> {
    let n = name.trim();
    let bad = n.is_empty()
        || n.len() > 120
        || n.starts_with('.')
        || n.ends_with('.')
        || n.contains(['/', '\\', ':'])
        || n.chars().any(char::is_control)
        || !n.contains('.');
    if bad {
        return Err(CamError::Pull(format!(
            "{name:?} isn't a plain file name with its type (such as Cube.sbp), so it can't go in the floor folder; pull it with --out FILE"
        )));
    }
    Ok(n)
}

/// The program name for a post of `job`. A sheet job's program starts with its nest name, so two
/// nests that each post "Sheet 1.sbp" do not collide on the floor. The nest name is the `name` in
/// the nest sidecar (`<sheet stem>.nest`), beside the sheet DXF the job was built from. A name that already
/// starts with the nest name (any case) is kept. Any other job keeps the name as given. A name that
/// is not a plain file name once the nest name is in front is refused, and the message says why.
/// A router stage job's program is named after the stage job itself, which starts with the nest name when the CAM queue built the job.
pub fn sheet_program_name(ws: &Workspace, job: &ProjectPath, name: &str) -> Result<String, CamError> {
    let root = ws.root();
    let records = CamRecords::load(root)?;
    let Some(sheet) = records.sheets.get(&job.key()) else { return Ok(name.to_string()) };
    if sheet.built["stage"].is_number() {
        let given = plain_program_name(name)?;
        let ext = Path::new(given).extension().and_then(|ext| ext.to_str()).unwrap_or_default();
        let name = format!("{}.{ext}", job.stem());
        plain_program_name(&name)?;
        return Ok(name);
    }
    let given = name.trim();
    let Some(nest) = nest_name_beside(&sheet.sheet.to_local(root)) else { return Ok(name.to_string()) };
    if given.is_empty() {
        return Ok(name.to_string());
    }
    let prefix = format!("{nest} ");
    if given.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(&prefix)) {
        return Ok(name.to_string());
    }
    let named = format!("{prefix}{given}");
    if plain_program_name(&named).is_err() {
        return Err(CamError::NotAllowed(format!(
            "the nest name {nest:?} can't start the program name {named:?}: a program name is a plain file name with its type, at most 120 characters, with no / \\ or :"
        )));
    }
    Ok(named)
}

/// The nest sidecar beside a sheet DXF is `<sheet stem>.nest`, for example `Sheet 1.nest`. Its
/// content is JSON. Pulls before 2026-12-08 wrote `<sheet stem>.nest.json`, and the upstream
/// PDM server analyzed each one as a design, which failed.
pub const NEST_SIDECAR_SUFFIX: &str = ".nest";
/// The sidecar name of pulls before 2026-12-08. The agent still reads it, and a pull refuses to
/// write beside it.
pub const OLD_NEST_SIDECAR_SUFFIX: &str = ".nest.json";

/// The sidecar names for a sheet stem, the new name first: `Sheet 1.nest`, `Sheet 1.nest.json`.
pub fn nest_sidecar_names(stem: &str) -> [String; 2] {
    [format!("{stem}{NEST_SIDECAR_SUFFIX}"), format!("{stem}{OLD_NEST_SIDECAR_SUFFIX}")]
}

/// The nest sidecar beside `dxf`: `<stem>.nest`, else `<stem>.nest.json` (a pull before
/// 2026-12-08). `None` when neither is a file.
pub fn nest_sidecar_beside(dxf: &Path) -> Option<PathBuf> {
    let stem = dxf.file_stem()?.to_str()?;
    nest_sidecar_names(stem).into_iter().map(|name| dxf.with_file_name(name)).find(|path| path.is_file())
}

/// The nest name in the sidecar beside `dxf` ([`nest_sidecar_beside`]). `None` when the sidecar is
/// missing, is not JSON, or has no `name`.
fn nest_name_beside(dxf: &Path) -> Option<String> {
    let text = std::fs::read_to_string(nest_sidecar_beside(dxf)?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let nest = value.get("name")?.as_str()?.trim();
    (!nest.is_empty()).then(|| nest.to_string())
}

fn same_file(a: &str, b: &Path) -> bool {
    Path::new(a) == b || a.eq_ignore_ascii_case(&b.display().to_string())
}

/// May a pull of `p` write to `dest`? Checked before anything is asked or written. A missing file
/// is fine. A file the agent pulled for this same job is replaced when it is unchanged. The
/// result is then that earlier pull, so a caller can say so. Without `replace`, these files are
/// refused: a changed copy of this job, a copy of another job (changed or not), and a file the
/// agent didn't pull.
pub fn check_floor_dest(ws: &Workspace, p: &CamProgram, dest: &Path, replace: bool) -> Result<Option<Pulled>, CamError> {
    if !dest.exists() {
        return Ok(None);
    }
    let records = CamRecords::load(ws.root())?;
    let Some(k) = records.pulled.iter().find(|x| same_file(&x.file, dest)).cloned() else {
        if replace {
            return Ok(None);
        }
        return Err(CamError::Pull(format!("{} is already there and the agent didn't pull it (pass --replace to overwrite it)", dest.display())));
    };
    if k.job != p.job {
        if replace {
            return Ok(None);
        }
        return Err(CamError::Pull(format!(
            "{} holds {} ({}), pulled for another job. It would be replaced by {} ({}). To go on, pull it under another name (`name` in pdm_cam_pull, or --out FILE), or pass --replace to overwrite it.",
            dest.display(),
            k.program,
            k.job,
            p.program,
            p.job
        )));
    }
    let unchanged = sha256_file(dest).map(|(s, _)| s).ok().as_deref() == Some(k.sha256.as_str());
    if unchanged || replace {
        return Ok(Some(k));
    }
    Err(CamError::Pull(format!("{} was changed on this PC since it was pulled; that change would be lost (pass --replace to overwrite it)", dest.display())))
}

/// Pull a released program to `dest` on this PC (the shop floor): its exact bytes, checked
/// against the record's hash, written read-only, and recorded. The file there is checked first by
/// [`check_floor_dest`]. This job's own unchanged pull is replaced. A changed copy of this job, a
/// copy of another job, and a file the agent didn't pull are replaced only with `replace`. A floor
/// edit is logged ([`log_floor_edits`]). The edited program itself is never sent.
pub fn pull_program(ws: &Workspace, record: &str, dest: &Path, replace: bool) -> Result<Pulled, CamError> {
    let server = ws.server();
    let p = server.cam_program(record)?;
    if !p.released() {
        return Err(CamError::Pull(format!(
            "{} ({}) isn't released to the floor{}; only programs the PE released are pulled",
            p.program,
            p.job,
            p.release_state.as_deref().map(|s| format!(" (it is {s})")).unwrap_or_default()
        )));
    }
    let bytes = server.cam_program_file(record)?;
    let sha = sha256_bytes(&bytes);
    if sha != p.sha256 {
        return Err(ServerError::HashMismatch { expected: p.sha256.clone(), actual: sha }.into());
    }
    let mut records = CamRecords::load(ws.root())?;
    if dest.exists() {
        check_floor_dest(ws, &p, dest, replace)?;
    }
    replace_file(dest, &bytes, true)?;
    // The program as pulled, to compare floor edits with later.
    let pristine = pristine_copy(ws.root(), &sha);
    if !pristine.exists() {
        if let Some(dir) = pristine.parent() {
            make_folder(dir)?;
        }
        write_atomic(&pristine, &bytes)?;
    }
    let pulled = Pulled {
        record: p.id.clone(),
        job: p.job.clone(),
        program: p.program.clone(),
        file: dest.display().to_string(),
        sha256: sha,
        at: now_secs(),
        logged_sha: None,
    };
    records.pulled.retain(|x| !same_file(&x.file, dest));
    records.pulled.push(pulled.clone());
    records.save(ws.root())?;
    Ok(pulled)
}

/// The setup sheet of a router stage program: `<job folder>/<base stem>-setup.md`, where the job
/// is `<base stem>-<stage>.camproj` for a stage in [`ROUTER_STAGES`]. `None` for any other job.
pub fn router_setup_sheet_of(job: &str) -> Option<ProjectPath> {
    let path = ProjectPath::new(job).ok()?;
    let name = path.file_name();
    let split = name.len().checked_sub(".camproj".len())?;
    let (stem, ext) = (name.get(..split)?, name.get(split..)?);
    if !ext.eq_ignore_ascii_case(".camproj") {
        return None;
    }
    for stage in ROUTER_STAGES {
        let Some(base) = stem.strip_suffix(stage).and_then(|s| s.strip_suffix('-')) else {
            continue;
        };
        if base.is_empty() {
            return None;
        }
        let setup = format!("{base}-setup.md");
        let text = match path.as_str().rsplit_once('/') {
            Some((folder, _)) => format!("{folder}/{setup}"),
            None => setup,
        };
        return ProjectPath::new(&text).ok();
    }
    None
}

/// What [`pull_router_setup_sheet`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupSheetPull {
    /// The setup sheet is at this file, read-only: written now, or already there with the same bytes.
    Pulled(PathBuf),
    /// Not pulled, with the reason for the operator.
    Note(String),
}

/// Pull the setup sheet of a released router program into `dir`, beside the program: the current
/// version of `<base stem>-setup.md` (see [`router_setup_sheet_of`]), checked against its hash and
/// written read-only. The three programs of one job share it, so a file there with the same bytes
/// is kept as it is. A different file there is replaced only with `replace`. `None` when the program
/// is not a router stage program. The setup sheet is not added to [`CamRecords`] and gets no
/// floor-edit tracking.
pub fn pull_router_setup_sheet(
    ws: &Workspace,
    program: &CamProgram,
    dir: &Path,
    replace: bool,
) -> Result<Option<SetupSheetPull>, CamError> {
    if !program.released() {
        return Err(CamError::Pull(format!(
            "{} ({}) isn't released to the floor{}; only programs the PE released bring a setup sheet",
            program.program,
            program.job,
            program
                .release_state
                .as_deref()
                .map(|s| format!(" (it is {s})"))
                .unwrap_or_default()
        )));
    }
    let Some(path) = router_setup_sheet_of(&program.job) else {
        return Ok(None);
    };
    let name = plain_program_name(path.file_name())?;
    let dest = dir.join(name);
    let server = ws.server();
    let Some(item) = server.find(&path)? else {
        return Ok(Some(SetupSheetPull::Note(format!(
            "the setup sheet {path} is not in the PDM, so only the program was pulled"
        ))));
    };
    let bytes = server.download(&item.current.id)?;
    let sha = sha256_bytes(&bytes);
    if sha != item.current.sha256 {
        return Err(ServerError::HashMismatch {
            expected: item.current.sha256.clone(),
            actual: sha,
        }
        .into());
    }
    if dest.exists() {
        if sha256_file(&dest).map(|(s, _)| s).ok().as_deref() == Some(sha.as_str()) {
            return Ok(Some(SetupSheetPull::Pulled(dest)));
        }
        if !replace {
            return Ok(Some(SetupSheetPull::Note(format!(
                "{} differs from the setup sheet in the PDM, so it was kept; pull again with --replace to overwrite it",
                dest.display()
            ))));
        }
    }
    replace_file(&dest, &bytes, true)?;
    Ok(Some(SetupSheetPull::Pulled(dest)))
}

/// What a pulled program's file is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PulledState {
    /// The file is the released program, still released, and the job's newest release.
    AsReleased,
    /// Changed on this PC since it was pulled (a floor edit): logged, with the lines changed, on
    /// this PC and for the PE; the edited program isn't sent.
    ChangedHere,
    Missing,
    /// Withdrawn, or no longer released.
    NoLongerReleased(String),
    /// The job has a newer released program.
    NewerRelease(Box<CamProgram>),
    /// The server couldn't be asked.
    Unchecked(String),
}

impl fmt::Display for PulledState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PulledState::AsReleased => write!(f, "as released"),
            PulledState::ChangedHere => write!(f, "changed on this PC since it was pulled (kept here; the change is logged, the program isn't sent)"),
            PulledState::Missing => write!(f, "the file is gone"),
            PulledState::NoLongerReleased(why) => write!(f, "no longer released: {why}"),
            PulledState::NewerRelease(p) => write!(f, "a newer release exists for this job: {} (record {})", p.file_name(), p.id),
            PulledState::Unchecked(why) => write!(f, "couldn't ask the server: {why}"),
        }
    }
}

/// Pulled programs whose file is still on this PC but that aren't released any more (withdrawn),
/// with their state on the server. One listing of the programs this account may see; a pulled
/// record missing from it is asked about on its own (a viewer sees released ones only).
pub fn withdrawn_pulls(ws: &Workspace) -> Result<Vec<(Pulled, String)>, CamError> {
    let records = CamRecords::load(ws.root())?;
    let here: Vec<&Pulled> = records.pulled.iter().filter(|p| Path::new(&p.file).exists()).collect();
    if here.is_empty() {
        return Ok(Vec::new());
    }
    let server = ws.server();
    let listed = server.cam_programs(None)?;
    let mut out = Vec::new();
    for p in here {
        let state = match listed.iter().find(|x| x.id == p.record) {
            Some(x) if x.released() => continue,
            Some(x) => x.release_state.clone().unwrap_or_else(|| "not released".into()),
            None => match server.cam_program(&p.record) {
                Ok(x) if x.released() => continue,
                Ok(x) => x.release_state.unwrap_or_else(|| "not released".into()),
                Err(ServerError::NotFound(_)) => "withdrawn".into(),
                Err(e) => return Err(e.into()),
            },
        };
        out.push((p.clone(), state));
    }
    Ok(out)
}

/// Every program pulled to this PC and what it is now: changed here, gone, withdrawn, or replaced
/// by a newer release of its job (the server is asked once per pulled file and once per job).
pub fn pulled_status(ws: &Workspace) -> Result<Vec<(Pulled, Vec<PulledState>)>, CamError> {
    let records = CamRecords::load(ws.root())?;
    let server = ws.server();
    let mut out = Vec::new();
    for p in &records.pulled {
        let mut states = Vec::new();
        match sha256_file(Path::new(&p.file)) {
            Err(_) => states.push(PulledState::Missing),
            Ok((sha, _)) if sha != p.sha256 => states.push(PulledState::ChangedHere),
            Ok(_) => {}
        }
        match server.cam_program(&p.record) {
            Ok(r) if !r.released() => states.push(PulledState::NoLongerReleased(r.release_state.unwrap_or_else(|| "not released".into()))),
            Ok(_) => {
                if let Ok(list) = server.cam_programs(Some(&p.job))
                    && let Some(newer) = list.into_iter().find(CamProgram::released)
                    && newer.id != p.record
                {
                    states.push(PulledState::NewerRelease(Box::new(newer)));
                }
            }
            Err(ServerError::NotFound(_)) => states.push(PulledState::NoLongerReleased("withdrawn, or not visible to this account".into())),
            Err(e) => states.push(PulledState::Unchecked(e.to_string())),
        }
        if states.is_empty() {
            states.push(PulledState::AsReleased);
        }
        out.push((p.clone(), states));
    }
    Ok(out)
}

fn pristine_copy(root: &Path, sha: &str) -> PathBuf {
    root.join(STATE_DIR).join(PRISTINE_DIR).join(sha)
}

/// The lines changed between two versions of a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDiff {
    /// The changed lines; none when there are too many to list (the counts say how many).
    pub lines: Option<Vec<EditLine>>,
    pub added: u32,
    pub removed: u32,
    pub note: String,
}

/// At most this many changed lines are listed; more and none are (never part of a list).
const MAX_LISTED: usize = 2000;
/// The changed region compared line by line is at most this big (lines before × lines after).
const MAX_DIFF_CELLS: usize = 4_000_000;
const MAX_LINE_CHARS: usize = 2000;

fn text_lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes).split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect()
}

/// A line as the server keeps it: tabs kept, other control characters shown as `?`, cut at
/// 2000 characters.
fn shown(line: &str) -> String {
    line.chars().take(MAX_LINE_CHARS).map(|c| if c.is_control() && c != '\t' { '?' } else { c }).collect()
}

/// The lines changed from `old` to `new` (text, line by line): the common start and end are
/// skipped, the rest compared exactly (longest common subsequence). Removed lines come first, with
/// their numbers in `old`; added lines with their numbers in `new`. A change too big to compare or
/// list gives the counts only, and says so.
pub fn line_diff(old: &[u8], new: &[u8]) -> LineDiff {
    let (a, b) = (text_lines(old), text_lines(new));
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    if am.len().saturating_mul(bm.len()) > MAX_DIFF_CELLS {
        return LineDiff {
            lines: None,
            added: count(bm.len()),
            removed: count(am.len()),
            note: format!(
                "too large to list: lines {}-{} of the program differ ({} lines then, {} now)",
                pre + 1,
                pre + am.len().max(1),
                am.len(),
                bm.len()
            ),
        };
    }
    let (n, m) = (am.len(), bm.len());
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if am[i] == bm[j] { dp[(i + 1) * w + j + 1] + 1 } else { dp[(i + 1) * w + j].max(dp[i * w + j + 1]) };
        }
    }
    let mut lines = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && am[i] == bm[j] {
            i += 1;
            j += 1;
        } else if i < n && (j == m || dp[(i + 1) * w + j] >= dp[i * w + j + 1]) {
            lines.push(EditLine { at: count(pre + i + 1), op: "-".into(), text: shown(&am[i]) });
            i += 1;
        } else {
            lines.push(EditLine { at: count(pre + j + 1), op: "+".into(), text: shown(&bm[j]) });
            j += 1;
        }
    }
    let added = count(lines.iter().filter(|l| l.op == "+").count());
    let removed = count(lines.iter().filter(|l| l.op == "-").count());
    if lines.len() > MAX_LISTED {
        return LineDiff { lines: None, added, removed, note: format!("too large to list: {} lines changed", lines.len()) };
    }
    LineDiff { lines: Some(lines), added, removed, note: String::new() }
}

/// A floor edit the agent logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FloorEditLogged {
    pub pulled: Pulled,
    /// The record queued for the server.
    pub record: String,
    pub added: Option<u32>,
    pub removed: Option<u32>,
    pub listed: bool,
    pub note: String,
    /// The changed lines, written beside the log.
    pub lines_file: PathBuf,
    pub os_user: String,
}

impl FloorEditLogged {
    /// One line for the agent's log.
    pub fn log_line(&self, host: &str) -> String {
        let counts = match (self.added, self.removed) {
            (Some(a), Some(r)) => format!("+{a} -{r} lines"),
            _ => "lines not compared".into(),
        };
        let user = if self.os_user.is_empty() { String::new() } else { format!(" (Windows user {})", self.os_user) };
        format!(
            "floor edit: {} (program record {}, job {}) changed on {host}{user}: {counts}{}; the lines are in {}; the edit is recorded for the PE (record {}), the program isn't sent",
            self.pulled.file,
            self.pulled.record,
            self.pulled.job,
            if self.listed { String::new() } else { format!(" ({})", self.note) },
            self.lines_file.display(),
            self.record
        )
    }
}

/// Log every pulled copy changed on this PC since it was pulled (a floor edit; decided 2026-11-25):
/// for each new edited state, once, the changed lines go in a file beside the log and a record
/// is queued for the server (who, which PC, when, the lines). The edited program itself is never
/// sent. A copy must have been left alone for `settle` (its modified time) before it is logged, so
/// a file being saved isn't; zero logs at once (before a pull replaces it).
pub fn log_floor_edits(ws: &Workspace, settle: std::time::Duration) -> Result<Vec<FloorEditLogged>, CamError> {
    let root = ws.root();
    let mut records = CamRecords::load(root)?;
    let mut logged = Vec::new();
    let os_user = crate::server::Holder::this_computer().user;
    for i in 0..records.pulled.len() {
        let p = records.pulled[i].clone();
        let path = Path::new(&p.file);
        let Ok(meta) = std::fs::metadata(path) else { continue };
        let Ok(now) = std::fs::read(path) else { continue };
        let sha_now = sha256_bytes(&now);
        if sha_now == p.sha256 || p.logged_sha.as_deref() == Some(sha_now.as_str()) {
            continue;
        }
        let modified = meta.modified().ok();
        if modified.is_some_and(|m| m.elapsed().unwrap_or_default() < settle) {
            continue;
        }
        let original = std::fs::read(pristine_copy(root, &p.sha256))
            .ok()
            .filter(|b| sha256_bytes(b) == p.sha256)
            .or_else(|| ws.server().cam_program_file(&p.record).ok().filter(|b| sha256_bytes(b) == p.sha256));
        let diff = match &original {
            Some(o) => line_diff(o, &now),
            None => LineDiff {
                lines: None,
                added: 0,
                removed: 0,
                note: "the program as pulled wasn't at hand, so the changed lines aren't listed".into(),
            },
        };
        let (added, removed) = if original.is_some() { (Some(diff.added), Some(diff.removed)) } else { (None, None) };
        let id = CamRecord::new_id();
        let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let lines_file = root.join(STATE_DIR).join(FLOOR_EDITS_DIR).join(format!("{id}.txt"));
        let mut text = format!(
            "{} changed on {} (Windows user {}), noticed {}\nprogram record {}, job {}\n",
            p.file,
            ws.holder().host,
            os_user,
            crate::lock::utc_now(),
            p.record,
            p.job
        );
        match &diff.lines {
            Some(lines) => {
                for l in lines {
                    text.push_str(&format!("{} {:>6}  {}\n", l.op, l.at, l.text));
                }
            }
            None => text.push_str(&format!("{}\n", diff.note)),
        }
        if let Some(dir) = lines_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_atomic(&lines_file, text.as_bytes())?;
        if let Ok(job) = ProjectPath::new(&p.job) {
            let record = CamRecord {
                id: id.clone(),
                event: CamEvent::FloorEdit {
                    program_record: p.record.clone(),
                    file_name,
                    sha256_before: p.sha256.clone(),
                    sha256_after: sha_now.clone(),
                    size_after: now.len() as u64,
                    lines: diff.lines.clone(),
                    added,
                    removed,
                    note: diff.note.clone(),
                    os_user: os_user.clone(),
                    file_modified: modified.and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
                },
                job,
                piece: None,
                posts: Vec::new(),
                machines: Vec::new(),
                connector: String::new(),
                connector_version: String::new(),
                shop_checked: false,
                warnings: Vec::new(),
                workstation: ws.holder().host.clone(),
                at: now_secs(),
            };
            records.queue(root, record, None)?;
        }
        records.pulled[i].logged_sha = Some(sha_now);
        logged.push(FloorEditLogged {
            pulled: p,
            record: id,
            added,
            removed,
            listed: diff.lines.is_some(),
            note: diff.note,
            lines_file,
            os_user: os_user.clone(),
        });
    }
    if !logged.is_empty() {
        records.save(root)?;
    }
    Ok(logged)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_router_stage_job_names_its_setup_sheet_and_no_other_job_does() {
        let want = Some("CAM/Nests/Panels/Sheet 1 0b9e-setup.md");
        for stage in ["1-mount", "2-inside", "3-outside"] {
            let job = format!("CAM/Nests/Panels/Sheet 1 0b9e-{stage}.camproj");
            assert_eq!(
                router_setup_sheet_of(&job)
                    .map(|p| p.as_str().to_string())
                    .as_deref(),
                want,
                "{job}"
            );
        }
        for job in [
            "CAM/Nests/Panels/Sheet 1.camproj",
            "CAM/Jobs/Cube.camproj",
            "CAM/Nests/Panels/-3-outside.camproj",
            "CAM/Nests/Panels/Sheet 1 0b9e-3-outside.sbp",
        ] {
            assert!(router_setup_sheet_of(job).is_none(), "{job}");
        }
    }

    #[test]
    fn a_windows_drive_path_keeps_only_its_file_name_on_every_platform() {
        let root = std::env::temp_dir().join("pdm-agent-machine-labels");
        let labels = vec![
            "C:/Shop/router.mch".to_string(),
            r"D:\Shop\Router 2.mch".to_string(),
            "ShopBot PRS5".to_string(),
            "C:router.mch".to_string(),
        ];
        assert_eq!(
            machine_labels(&root, &labels),
            vec!["router.mch", "Router 2.mch", "ShopBot PRS5", "C:router.mch"],
            "a drive path from a Windows PC never reaches the server whole"
        );
    }

    #[test]
    fn repoint_warnings_name_the_file_and_the_project_path_and_no_folder() {
        let root = std::env::temp_dir().join("PDM-root");
        let cps = root.join("Shop").join("router.cps").display().to_string();
        let mch = root.join("Shop").join("router.mch").display().to_string();
        let result = json!({"repointed": [
            {"what": "setup Sheet's post", "from": "C:/Users/someone/PDM/Shop/router.cps", "to": cps},
            {"what": "the machine", "from": "C:\\Users\\someone\\PDM\\Shop\\router.mch", "to": mch}]});
        let warnings = repoint_warnings(&root, &result);
        assert_eq!(
            warnings,
            vec![
                "the template names another computer's file router.cps as setup Sheet's post, so the job uses this computer's copy Shop/router.cps".to_string(),
                "the template names another computer's file router.mch as the machine, so the job uses this computer's copy Shop/router.mch".to_string(),
            ]
        );
        let root_text = root.display().to_string();
        for w in &warnings {
            assert!(!w.contains("Users"), "{w}");
            assert!(!w.contains(":/"), "{w}");
            assert!(!w.contains(":\\"), "{w}");
            assert!(!w.contains(&root_text), "{w}");
            assert!(!w.contains("the template's the"), "{w}");
        }
    }

    #[test]
    fn a_repointed_file_outside_the_root_is_shown_by_its_name() {
        let root = std::env::temp_dir().join("PDM-root");
        let to = std::env::temp_dir().join("elsewhere").join("Shop").join("router.mch").display().to_string();
        let result = json!({"repointed": [{"what": "the machine", "from": "C:/Users/someone/PDM/Shop/router.mch", "to": to}]});
        assert_eq!(
            repoint_warnings(&root, &result),
            vec!["the template names another computer's file router.mch as the machine, so the job uses this computer's copy router.mch".to_string()]
        );
    }

    #[test]
    fn an_entry_without_the_three_texts_is_skipped() {
        let root = std::env::temp_dir().join("PDM-root");
        let result = json!({"repointed": [{"what": "the machine", "from": "C:/Users/someone/PDM/Shop/router.mch"}]});
        assert!(repoint_warnings(&root, &result).is_empty());
        assert!(repoint_warnings(&root, &json!({})).is_empty());
    }

    #[test]
    fn file_name_of_splits_at_both_separators() {
        assert_eq!(file_name_of("C:/a/b.cps"), "b.cps");
        assert_eq!(file_name_of("C:\\a\\b.mch"), "b.mch");
        assert_eq!(file_name_of("b.cps"), "b.cps");
    }
}
