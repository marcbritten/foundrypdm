//! CAM jobs on the PDM server. The engineer's PC queues a job. A CAM PC's runner claims it, runs
//! it and reports the end.
//!
//! `cam.build` names a piece's checked-in version. `cam.sheet` holds a sheet plan, as
//! `pdm_cam_sheet_job` takes it. The runner runs only the tools in [`RUNNER_TOOLS`], as the user,
//! with no prompt. It never releases a program: the engineer does that on the server.

use crate::activity::Note;
use crate::mcp_server::{Caller, PdmTools};
use pdm_agent_core::cam::{CamRecords, refused_program_extension};
use pdm_agent_core::config::{RunnerConfig, valid_pool};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{AgentJob, Server, ServerError};
use pdm_agent_core::store::STATE_DIR;
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The kind of a build job.
pub const BUILD: &str = "cam.build";
/// The kind of a sheet job.
pub const SHEET: &str = "cam.sheet";
/// The server feature that says it runs agent jobs.
pub const FEATURE: &str = "agent_jobs";
/// The only tools a runner runs for a job. The payload never names one.
pub const RUNNER_TOOLS: [&str; 5] = ["pdm_cam_push", "pdm_cam_refresh", "pdm_cam_sheet_job", "pdm_cam_post", "pdm_get_latest"];
/// Queued jobs kept in the state folder, newest last.
const KEEP: usize = 100;
/// The file in the state folder that keeps the queued jobs.
const FILE: &str = "queued-jobs.json";
/// Longest error text sent to the server, in characters.
const MAX_ERROR: usize = 1500;
/// Part of the text the CAM build gives when the job already exists.
const JOB_EXISTS: &str = "already exists; the agent never builds over a job";

/// A job this PC queued, as it is kept in the state folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedJob {
    pub id: String,
    pub kind: String,
    pub pool: String,
    /// The piece's project path, or the sheet job's.
    pub what: String,
    pub queued_at: String,
    /// The last status the server gave.
    pub status: String,
}

impl QueuedJob {
    fn to_value(&self) -> Value {
        json!({"id": self.id, "kind": self.kind, "pool": self.pool, "what": self.what, "queued_at": self.queued_at, "status": self.status})
    }

    /// A kept row. A row that lacks its id, kind, pool, what or status is none.
    fn from_value(v: &Value) -> Option<QueuedJob> {
        let text = |key: &str| v[key].as_str().map(str::to_string);
        Some(QueuedJob {
            id: text("id")?,
            kind: text("kind")?,
            pool: text("pool")?,
            what: text("what")?,
            queued_at: text("queued_at").unwrap_or_default(),
            status: text("status")?,
        })
    }
}

/// A checked `cam.build` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildPayload {
    pub piece: ProjectPath,
    pub item_id: String,
    pub version_id: String,
    pub version: u32,
    pub sha256: String,
    pub post: bool,
    pub out: Option<String>,
}

/// A checked `cam.sheet` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct SheetPayload {
    pub router: Option<RouterRequest>,
    pub plan: Value,
    pub post: bool,
    pub out: Option<String>,
}

/// A web request names a nest sheet and the shop tools. The runner obtains the contour IDs.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterRequest {
    pub nest: String,
    pub sheet_index: u32,
    pub mount_tool: String,
    pub inside_tool: String,
    pub outside_tool: String,
    /// How the inside cut-outs are held: `vacuum`, `tabs` or `onion_skin`.
    /// Absent, the shop's hold settings decide.
    #[serde(default)]
    pub inside_hold: Option<String>,
    /// The sheet's CamCraft material word, when the queue names one.
    #[serde(default)]
    pub material: Option<String>,
}

fn text_field(v: &Value, key: &str) -> Result<String, String> {
    match v.get(key) {
        None | Some(Value::Null) => Err(format!("`{key}` is missing")),
        Some(Value::String(s)) if s.trim().is_empty() => Err(format!("`{key}` is empty")),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("`{key}` must be text")),
    }
}

fn flag_field(v: &Value, key: &str) -> Result<bool, String> {
    match v.get(key) {
        None | Some(Value::Null) => Err(format!("`{key}` is missing")),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("`{key}` must be true or false")),
    }
}

fn number_field(v: &Value, key: &str) -> Result<u32, String> {
    match v.get(key) {
        None | Some(Value::Null) => Err(format!("`{key}` is missing")),
        Some(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("`{key}` must be a whole number")),
    }
}

/// A program's file name: plain text, with no folder in it.
pub fn check_program_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("`out` is empty".into());
    }
    if name.contains(['/', '\\']) {
        return Err(format!("`out` must be a file name, not a path: {name}"));
    }
    if name.chars().count() > 120 {
        return Err("`out` is longer than 120 characters".into());
    }
    if let Some(why) = refused_program_extension(name, None) {
        return Err(why);
    }
    Ok(())
}

/// The `out` of a payload: required with `post`, and a plain file name.
fn out_field(v: &Value, post: bool) -> Result<Option<String>, String> {
    let out = match v.get("out") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("`out` must be text".into()),
    };
    if post && out.is_none() {
        return Err("`out` is required when `post` is true, such as Plate.sbp".into());
    }
    if let Some(name) = &out {
        check_program_name(name)?;
    }
    Ok(out)
}

/// A `cam.build` payload, checked. The error names the field.
pub fn build_payload(v: &Value) -> Result<BuildPayload, String> {
    if !v.is_object() {
        return Err("the payload is not an object".into());
    }
    let piece = ProjectPath::new(&text_field(v, "piece")?).map_err(|e| format!("`piece`: {e}"))?;
    let post = flag_field(v, "post")?;
    Ok(BuildPayload {
        piece,
        item_id: text_field(v, "item_id")?,
        version_id: text_field(v, "version_id")?,
        version: number_field(v, "version")?,
        sha256: text_field(v, "sha256")?,
        post,
        out: out_field(v, post)?,
    })
}

/// A `cam.sheet` payload, checked. The plan is kept as it was sent.
pub fn sheet_payload(v: &Value) -> Result<SheetPayload, String> {
    if !v.is_object() {
        return Err("the payload is not an object".into());
    }
    if let Some(router) = v.get("router") {
        let router: RouterRequest = serde_json::from_value(router.clone()).map_err(|e| format!("router: {e}"))?;
        if router.nest.len() != 36 || !router.nest.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') || [&router.mount_tool, &router.inside_tool, &router.outside_tool].iter().any(|name| name.trim().is_empty()) {
            return Err("a router request needs a nest id and a tool for each of the three programs".into());
        }
        if router.inside_hold.as_deref().is_some_and(|h| !matches!(h, "vacuum" | "tabs" | "onion_skin")) {
            return Err("a router request's inside_hold must be vacuum, tabs or onion_skin".into());
        }
        if router.material.as_deref().is_some_and(|m| !pdm_agent_camcraft::sheet::CAMCRAFT_MATERIALS.contains(&m)) {
            return Err("a router request's material must be a CamCraft material word".into());
        }
        return Ok(SheetPayload { router: Some(router), out: None, post: true, plan: Value::Null });
    }
    let plan = match v.get("plan") {
        Some(p) if p.is_object() => p.clone(),
        None | Some(Value::Null) => return Err("`plan` is missing".into()),
        Some(_) => return Err("`plan` must be an object".into()),
    };
    text_field(&plan, "dxf").map_err(|e| format!("plan: {e}"))?;
    text_field(&plan, "job").map_err(|e| format!("plan: {e}"))?;
    if !plan["operations"].is_array() {
        return Err("plan: `operations` must be a list".into());
    }
    let post = flag_field(v, "post")?;
    Ok(SheetPayload { router: None, out: out_field(v, post)?, post, plan })
}

/// Refuses a server with no agent jobs, in the words the user needs.
pub fn check_offer(server: &dyn Server) -> Result<(), String> {
    if server.offers(FEATURE) { Ok(()) } else { Err("this PDM server cannot queue CAM jobs; build the job here with cam-push".into()) }
}

/// The pool for a job: the one given, else the configured one. A name the server would refuse is
/// an error.
pub fn pick_pool(given: Option<&str>, configured: Option<&str>) -> Result<String, String> {
    let pool = given.or(configured).ok_or("no pool for the job: pass --pool, or set runner_pool in [cam] of the configuration")?;
    valid_pool(pool)?;
    Ok(pool.to_string())
}

fn now() -> String {
    pdm_agent_core::lock::utc_now()
}

fn state_file(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(FILE)
}

/// The queued jobs kept here. A missing file is none.
pub fn load(root: &Path) -> Result<Vec<QueuedJob>, String> {
    let file = state_file(root);
    match std::fs::read(&file) {
        Ok(bytes) => {
            let v: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display()))?;
            Ok(v["jobs"].as_array().into_iter().flatten().filter_map(QueuedJob::from_value).collect())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

fn save(root: &Path, jobs: &[QueuedJob]) -> Result<(), String> {
    let file = state_file(root);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let rows: Vec<Value> = jobs.iter().map(QueuedJob::to_value).collect();
    let bytes = serde_json::to_vec_pretty(&json!({"jobs": rows})).map_err(|e| e.to_string())?;
    pdm_agent_core::fsutil::write_atomic(&file, &bytes).map_err(|e| e.to_string())
}

/// Keep a queued job, and drop the oldest past [`KEEP`].
fn remember(root: &Path, job: QueuedJob) -> Result<(), String> {
    let mut jobs = load(root)?;
    jobs.push(job);
    let over = jobs.len().saturating_sub(KEEP);
    jobs.drain(..over);
    save(root, &jobs)
}

fn is_final_status(status: &str) -> bool {
    matches!(status, "done" | "failed" | "cancelled")
}

/// Send a payload to the server and keep it in the queued list. The error says how far it got.
fn submit(ws: &Workspace, kind: &str, pool: &str, what: &str, payload: &Value) -> Result<AgentJob, String> {
    let job = ws.server().queue_job(kind, pool, payload).map_err(|e| e.to_string())?;
    let entry = QueuedJob { id: job.id.clone(), kind: kind.into(), pool: pool.into(), what: what.into(), queued_at: now(), status: job.status.clone() };
    remember(ws.root(), entry).map_err(|e| format!("queued as {}, but the list of queued jobs couldn't be saved: {e}", job.id))?;
    Ok(job)
}

/// Queue a build of a piece's current checked-in version. The piece must be in the PDM.
pub fn queue_build(ws: &Workspace, pool: &str, piece: &ProjectPath, post_out: Option<&str>) -> Result<AgentJob, String> {
    check_offer(ws.server())?;
    let item = ws.server().find(piece).map_err(|e| e.to_string())?.ok_or_else(|| format!("{piece} isn't in the PDM. Check it in first."))?;
    let payload = json!({
        "piece": piece.as_str(),
        "item_id": item.id,
        "version_id": item.current.id,
        "version": item.current.number,
        "sha256": item.current.sha256,
        "post": post_out.is_some(),
        "out": post_out,
    });
    build_payload(&payload)?;
    submit(ws, BUILD, pool, piece.as_str(), &payload)
}

/// Queue a sheet job from a plan, as `pdm_cam_sheet_job` takes it.
pub fn queue_sheet(ws: &Workspace, pool: &str, mut plan: Value, post_out: Option<&str>) -> Result<AgentJob, String> {
    check_offer(ws.server())?;
    // The CAM PC has no local root of the engineer's. Each file goes as a project path.
    for key in ["dxf", "job"] {
        if let Some(text) = plan[key].as_str() {
            let p = ws.resolve(Path::new(text)).map_err(|e| format!("the plan's {key} {text} is not in the local root: {e}"))?;
            plan[key] = json!(p.as_str());
        }
    }
    let payload = json!({"plan": plan, "post": post_out.is_some(), "out": post_out});
    let checked = sheet_payload(&payload)?;
    let what = checked.plan["job"].as_str().unwrap_or_default().to_string();
    submit(ws, SHEET, pool, &what, &payload)
}

/// Each queued job with the server's answer for it (`None` when the server couldn't say). With
/// `only_open`, the jobs already final are left out. New statuses are kept.
fn read_jobs(server: &dyn Server, root: &Path, only_open: bool) -> Result<Vec<(QueuedJob, Option<AgentJob>)>, String> {
    let mut stored = load(root)?;
    let mut out = Vec::new();
    let mut changed = false;
    stored.retain_mut(|q| {
        if only_open && is_final_status(&q.status) {
            return true;
        }
        match server.job(&q.id) {
            Ok(job) => {
                if q.status != job.status {
                    q.status.clone_from(&job.status);
                    changed = true;
                }
                out.push((q.clone(), Some(job)));
                true
            }
            Err(ServerError::NotFound(_)) => {
                eprintln!("queued CAM job {} is no longer on the server", q.id);
                changed = true;
                false
            }
            Err(_) => {
                out.push((q.clone(), None));
                true
            }
        }
    });
    if changed {
        save(root, &stored)?;
    }
    Ok(out)
}

/// Every queued job, with its status read again from the server.
pub fn read_all(server: &dyn Server, root: &Path) -> Result<Vec<(QueuedJob, Option<AgentJob>)>, String> {
    read_jobs(server, root, false)
}

/// The open queued jobs that the server now reports final, with their answers. One read per job.
pub fn finished(server: &dyn Server, root: &Path) -> Result<Vec<(QueuedJob, AgentJob)>, String> {
    Ok(read_jobs(server, root, true)?.into_iter().filter_map(|(q, job)| job.filter(AgentJob::is_final).map(|job| (q, job))).collect())
}

/// The names of the programs a done job posted, from its result.
fn posted_names(result: Option<&Value>) -> Vec<String> {
    result.and_then(|r| r["posted"].as_array()).into_iter().flatten().filter_map(|p| p["name"].as_str().map(str::to_string)).collect()
}

/// The tray note for a queued job that finished.
pub fn note_for(q: &QueuedJob, job: &AgentJob) -> Note {
    let by = job.claimed_by.as_deref().unwrap_or("the CAM PC");
    match job.status.as_str() {
        "done" => {
            let names = posted_names(job.result.as_ref());
            let posted = if names.is_empty() { String::new() } else { format!(" Posted: {}.", names.join(", ")) };
            Note { warning: false, title: "CAM job done".into(), text: format!("The CAM job for {} is done on {by}.{posted}", q.what) }
        }
        "cancelled" => Note { warning: true, title: "CAM job cancelled".into(), text: format!("The CAM job for {} was cancelled.", q.what) },
        _ => Note { warning: true, title: "CAM job failed".into(), text: format!("The CAM job for {} failed on {by}: {}", q.what, job.last_error) },
    }
}

/// One line for a person: the job, its pool, its status and who has it.
pub fn describe(q: &QueuedJob, job: Option<&AgentJob>) -> String {
    let status = job.map_or_else(|| format!("{} (server not reached)", q.status), |j| j.status.clone());
    let by = job.and_then(|j| j.claimed_by.as_deref()).map(|b| format!(", claimed by {b}")).unwrap_or_default();
    let error = job.filter(|j| !j.last_error.is_empty()).map(|j| format!(": {}", j.last_error)).unwrap_or_default();
    format!("{}  {}  {}  pool {}  {status}{by}{error}", q.id, q.kind, q.what, q.pool)
}

/// A queued job as the MCP tools answer it.
pub fn job_json(job: &AgentJob) -> Value {
    json!({"id": job.id, "kind": job.kind, "pool": job.pool, "status": job.status})
}

/// The queued jobs as the MCP read tool answers them.
pub fn listing(server: &dyn Server, root: &Path) -> Result<Value, String> {
    let rows = read_all(server, root)?;
    Ok(Value::Array(
        rows.iter()
            .map(|(q, job)| {
                json!({
                    "id": q.id,
                    "kind": q.kind,
                    "pool": q.pool,
                    "what": q.what,
                    "queued_at": q.queued_at,
                    "status": job.as_ref().map_or_else(|| q.status.clone(), |j| j.status.clone()),
                    "progress": job.as_ref().and_then(|j| j.progress),
                    "claimed_by": job.as_ref().and_then(|j| j.claimed_by.clone()),
                    "last_error": job.as_ref().map(|j| j.last_error.clone()),
                })
            })
            .collect(),
    ))
}

/// What a runner step stopped on: an end asked for, or a failure with its text.
enum Stop {
    Ended,
    Failed(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Stop {
        Stop::Failed(why)
    }
}

impl From<&str> for Stop {
    fn from(why: &str) -> Self {
        Self::Failed(why.into())
    }
}

/// How often a runner tells the server it is there.
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// How long the sheet template's tools are kept. Reading them starts CamCraft, so it isn't done
/// for each report.
const TEMPLATE_TOOLS_KEPT: Duration = Duration::from_secs(30 * 60);
/// How long a runner waits after a failed read before it reads the template again.
const TEMPLATE_TOOLS_RETRY: Duration = Duration::from_secs(5 * 60);

/// What a runner last reported: who it is, when, and the sheet template's tools as last read.
#[derive(Default)]
pub struct RunnerReport {
    id: Option<String>,
    sent: Option<Instant>,
    read: Option<Instant>,
    tools: Option<Value>,
}

impl RunnerReport {
    /// Report this runner's pool and sheet-template tools to the server when a report is due, so
    /// the Build router programs dialog can offer lists. A template that can't be read leaves the
    /// report with the pool only.
    pub fn send_when_due(&mut self, tools: &mut PdmTools<'_, '_>, cfg: &RunnerConfig) -> Result<(), String> {
        if self.sent.is_some_and(|t| t.elapsed() < REPORT_EVERY) {
            return Ok(());
        }
        self.sent = Some(Instant::now());
        let kept = if self.tools.is_some() { TEMPLATE_TOOLS_KEPT } else { TEMPLATE_TOOLS_RETRY };
        let mut unread = None;
        if self.read.is_none_or(|t| t.elapsed() >= kept) {
            self.read = Some(Instant::now());
            match tools.read_tool("pdm_cam_template_tools", &Value::Null) {
                Some(Ok(v)) => self.tools = v.get("tools").filter(|t| t.as_array().is_some_and(|t| !t.is_empty())).cloned(),
                Some(Err(e)) => {
                    self.tools = None;
                    unread = Some(e);
                }
                None => unread = Some("the PDM agent has no tool pdm_cam_template_tools".into()),
            }
        }
        let id = self.id.get_or_insert_with(|| run_id(std::process::id()));
        match tools.workspace.server().report_runner(&cfg.pool, id, self.tools.as_ref()) {
            // A server from before the reports: the dialog there takes typed names.
            Ok(()) | Err(ServerError::NoRoute(_)) => {}
            Err(e) => return Err(e.to_string()),
        }
        unread.map_or(Ok(()), |e| Err(format!("only the pool was reported, the sheet template's tools couldn't be read: {e}")))
    }
}

/// An id for this run of the agent, so two runners of one pool are told apart.
fn run_id(pid: u32) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("runner-{pid}-{nanos}")
}

/// Take one job for this runner. `None`: nothing waits in the pool for these kinds.
pub fn claim(server: &dyn Server, cfg: &RunnerConfig) -> Result<Option<AgentJob>, ServerError> {
    server.claim_job(&cfg.pool, &cfg.kinds, cfg.lease_seconds)
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Run one claimed job to its end, then report the end to the server. `say` gets one line at the
/// start and one at the end. A failure is the job's error, never a panic. Returns the job as the
/// server now has it, when the report reached it.
pub fn run_claimed(tools: &mut PdmTools<'_, '_>, cfg: &RunnerConfig, job: &AgentJob, say: &dyn Fn(&str)) -> Option<AgentJob> {
    say(&format!("CAM job {} ({}) started on pool {}", job.id, job.kind, job.pool));
    let outcome = run_steps(tools, cfg, job, say);
    let server = tools.workspace.server();
    let reported = match outcome {
        Ok(result) => server.finish_job(&job.id, true, Some(&result), None),
        Err(Stop::Ended) => server.finish_job(&job.id, false, None, Some("ended")),
        Err(Stop::Failed(why)) => server.finish_job(&job.id, false, None, Some(&cut(&why, MAX_ERROR))),
    };
    match reported {
        Ok(done) => {
            say(&format!("CAM job {} is {}", done.id, done.status));
            Some(done)
        }
        Err(e) => {
            say(&format!("CAM job {} couldn't be reported as finished: {e}", job.id));
            None
        }
    }
}

fn run_steps(tools: &mut PdmTools<'_, '_>, cfg: &RunnerConfig, job: &AgentJob, say: &dyn Fn(&str)) -> Result<Value, Stop> {
    progress(tools, cfg, &job.id, 5, "Starting", say)?;
    let skipped = bring_in_shop(tools)?;
    match job.kind.as_str() {
        BUILD => {
            let payload = build_payload(&job.payload)?;
            build(tools, cfg, job, &payload, &skipped, say)
        }
        SHEET => {
            let payload = sheet_payload(&job.payload)?;
            sheet(tools, cfg, job, &payload, &skipped, say)
        }
        other => Err(Stop::Failed(format!("this runner does not run {other} jobs"))),
    }
}

/// Report progress. An end asked for stops the job. A report that fails is only logged.
fn progress(tools: &PdmTools<'_, '_>, cfg: &RunnerConfig, id: &str, pct: u8, note: &str, say: &dyn Fn(&str)) -> Result<(), Stop> {
    match tools.workspace.server().job_progress(id, Some(pct), Some(note), cfg.lease_seconds) {
        Ok(true) => Err(Stop::Ended),
        Ok(false) => Ok(()),
        Err(e) => {
            say(&format!("CAM job {id}: progress not sent: {e}"));
            Ok(())
        }
    }
}

/// Bring the shop files (the PDM items under `shop_dir`) to their current versions here. A shop
/// file checked out on this PC is left as it is. Returns the project paths of those files. Without
/// `shop_dir` there are none.
fn bring_in_shop(tools: &mut PdmTools<'_, '_>) -> Result<Vec<String>, Stop> {
    let Some(dir) = tools.shop_dir.clone() else {
        return Ok(Vec::new());
    };
    let items = tools.workspace.server().items().map_err(|e| Stop::Failed(e.to_string()))?;
    let prefix = format!("{}/", dir.key());
    let shop: Vec<ProjectPath> = items.into_iter().map(|i| i.path).filter(|p| p.key().starts_with(&prefix)).collect();
    let mut skipped = Vec::new();
    for path in &shop {
        if tools.workspace.state().get(path).is_some_and(|file| file.checked_out) {
            skipped.push(path.as_str().to_string());
            continue;
        }
        tool(tools, "pdm_get_latest", json!({"path": path.as_str()})).map_err(|why| Stop::Failed(format!("the shop file {path} couldn't be brought in: {why}")))?;
    }
    Ok(skipped)
}

/// Run one of the runner's tools as the user, with no prompt. Any other name is refused.
fn tool(tools: &mut PdmTools<'_, '_>, name: &str, args: Value) -> Result<Value, String> {
    if !RUNNER_TOOLS.contains(&name) {
        return Err(format!("this runner does not run {name}"));
    }
    tools.change_tool(name, &args, Caller::User).unwrap_or_else(|| Err(format!("the PDM agent has no tool {name}")))
}

/// A job's path as a project path. The CAM tools answer with the job's local file, so it is read
/// back to the project path the server knows.
fn job_project_path(tools: &PdmTools<'_, '_>, local_or_project: &str) -> Result<String, Stop> {
    tools.workspace.resolve(Path::new(local_or_project)).map(|p| p.as_str().to_string()).map_err(|e| Stop::Failed(e.to_string()))
}

fn text_of(v: &Value, key: &str) -> Result<String, Stop> {
    v[key].as_str().map(str::to_string).ok_or_else(|| Stop::Failed(format!("the PDM agent's answer has no `{key}`")))
}

/// Post the job's program, and say what was written: its name and digest.
fn post(tools: &mut PdmTools<'_, '_>, job: &str, out: &str) -> Result<Vec<Value>, Stop> {
    let answer = tool(tools, "pdm_cam_post", json!({"path": job, "out": out}))?;
    let file = text_of(&answer, "file")?;
    let path = PathBuf::from(&file);
    let name = path.file_name().map_or_else(|| file.clone(), |n| n.to_string_lossy().into_owned());
    let mut entry = json!({"name": name, "id": answer["record_id"]});
    if let Ok((sha, _)) = sha256_file(&path) {
        entry["sha256"] = json!(sha);
    }
    Ok(vec![entry])
}

/// The waiting CAM records, sent now. A failure is reported in the result, not as a failed job.
fn send_records(tools: &PdmTools<'_, '_>) -> Value {
    match pdm_agent_core::cam::send_cam_records(&*tools.workspace) {
        Ok(sent) => json!({"sent": sent.sent, "waiting": sent.waiting}),
        Err(e) => json!({"sent": 0, "waiting": 0, "error": e.to_string()}),
    }
}

fn result(tools: &PdmTools<'_, '_>, job: Value, connector: Value, version: Value, step_copy: bool, posted: Vec<Value>, shop_checked_out: &[String]) -> Value {
    json!({
        "job": job,
        "connector": connector,
        "version": version,
        "step_copy": step_copy,
        "posted": posted,
        "shop_checked_out": shop_checked_out,
        "records": send_records(tools),
        "workstation": tools.workspace.holder().host,
    })
}

fn build(tools: &mut PdmTools<'_, '_>, cfg: &RunnerConfig, job: &AgentJob, p: &BuildPayload, skipped: &[String], say: &dyn Fn(&str)) -> Result<Value, Stop> {
    let item = tools.workspace.server().find(&p.piece).map_err(|e| e.to_string())?.ok_or_else(|| format!("{} isn't in the PDM", p.piece))?;
    if item.current.id != p.version_id {
        return Err(Stop::Failed(format!(
            "the piece has a newer version ({}) than the queued one ({}); queue it again",
            item.current.number, p.version
        )));
    }
    let piece = p.piece.as_str();
    // A job that exists is brought to the current version, not built over.
    let (job_path, connector, step_copy) = match tool(tools, "pdm_cam_push", json!({"path": piece})) {
        Ok(v) => (job_project_path(tools, &text_of(&v, "job")?)?, v["connector"].clone(), !v["step_copy"].is_null()),
        Err(why) if why.contains(JOB_EXISTS) => {
            // Count the piece's jobs before any refresh: a refresh re-imports the model into each.
            let records = CamRecords::load(tools.workspace.root()).map_err(|e| Stop::Failed(e.to_string()))?;
            match records.of_piece(&p.piece).len() {
                0 => return Err(Stop::Failed(format!("the CAM records on this PC do not list a job for {piece}, so the job can't be refreshed"))),
                1 => {}
                n => return Err(Stop::Failed(format!("{piece} has {n} CAM jobs on the CAM PC. Refresh and post one of them by hand."))),
            }
            let v = tool(tools, "pdm_cam_refresh", json!({"path": piece}))?;
            let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
            if jobs.is_empty() {
                return Err(Stop::Failed(format!("{piece} has no CAM job to refresh")));
            }
            (job_project_path(tools, &text_of(&jobs[0], "job")?)?, Value::Null, !jobs[0]["step_copy"].is_null())
        }
        Err(why) => return Err(Stop::Failed(why)),
    };
    progress(tools, cfg, &job.id, 50, "Built", say)?;
    let mut posted = Vec::new();
    if let Some(out) = p.out.as_deref().filter(|_| p.post) {
        posted = post(tools, &job_path, out)?;
        progress(tools, cfg, &job.id, 90, "Posted", say)?;
    }
    Ok(result(tools, json!(job_path), connector, json!(p.version), step_copy, posted, skipped))
}

fn sheet(tools: &mut PdmTools<'_, '_>, cfg: &RunnerConfig, job: &AgentJob, p: &SheetPayload, skipped: &[String], say: &dyn Fn(&str)) -> Result<Value, Stop> {
    let (plan, out) = if let Some(router) = &p.router {
        let out = router_out(tools, None)?;
        (router_plan(tools, job, router)?, Some(out))
    } else {
        let dxf = text_of(&p.plan, "dxf")?;
        let path = tools.workspace.resolve(Path::new(&dxf)).map_err(|e| e.to_string())?;
        sync_sheet(tools, &path)?;
        let out = p.out.as_deref().filter(|_| p.post);
        if p.post && p.plan["mode"] == "router_3_stage" {
            router_out(tools, out)?;
        }
        (p.plan.clone(), out.map(str::to_owned))
    };
    let built = tool(tools, "pdm_cam_sheet_job", json!({"plan": plan}))?;
    progress(tools, cfg, &job.id, 50, "Built", say)?;
    if let Some(programs) = built["programs"].as_array() {
        let mut posted = Vec::new();
        let mut jobs = Vec::new();
        if let Some(out) = &out {
            // The programs posted so far, by program name: a failure partway keeps their NC
            // records and the built jobs, so the error says how to finish instead of letting a
            // retry post a program twice.
            let mut done = Vec::new();
            for stage in programs {
                let path = text_of(stage, "job")?;
                let mut entries = match post(tools, &path, out) {
                    Ok(entries) => entries,
                    Err(Stop::Failed(why)) => {
                        let kept = if done.is_empty() {
                            String::new()
                        } else {
                            format!(" Program {} was posted already and its NC record stays with the PDM.", done.join(","))
                        };
                        return Err(Stop::Failed(format!(
                            "{why}{kept} The built jobs stay: post the missing programs one by one with pdm_cam_post (queueing them again is refused, since a job is never built over)."
                        )));
                    }
                    Err(stop) => return Err(stop),
                };
                for entry in &mut entries {
                    let id = text_of(entry, "id")?;
                    tools.workspace.server().cam_program(&id).map_err(|e| format!("program {path} posted locally, but the PDM could not confirm NC record {id}: {e}"))?;
                    entry["stage"] = stage["stage"].clone();
                }
                done.push(entries.first().and_then(|e| e["name"].as_str()).map(str::to_string).unwrap_or_else(|| path.clone()));
                posted.extend(entries);
                jobs.push(path);
                let number = u8::try_from(stage["stage"].as_u64().unwrap_or_default()).map_err(|e| e.to_string())?;
                progress(tools, cfg, &job.id, 50 + 13 * number, &format!("Posted program {number}"), say)?;
            }
        } else {
            jobs = programs.iter().map(|stage| text_of(stage, "job")).collect::<Result<_, _>>()?;
        }
        let mut answer = result(tools, json!(jobs), built["connector"].clone(), built["sheet_version"].clone(), false, posted, skipped);
        answer["setup_sheet"] = built["setup_sheet_file"].clone();
        return Ok(answer);
    }
    let job_path = job_project_path(tools, &text_of(&built, "job")?)?;
    let mut posted = Vec::new();
    if let Some(out) = out.as_deref() {
        posted = post(tools, &job_path, out)?;
        progress(tools, cfg, &job.id, 90, "Posted", say)?;
    }
    Ok(result(tools, json!(job_path), built["connector"].clone(), built["sheet_version"].clone(), false, posted, skipped))
}

fn sync_sheet(tools: &mut PdmTools<'_, '_>, dxf_path: &ProjectPath) -> Result<(), Stop> {
    if tools.workspace.server().find(dxf_path).map_err(|e| e.to_string())?.is_none() {
        return Err(Stop::Failed(format!("the sheet {dxf_path} isn't in the PDM; check it in, then queue the job again")));
    }
    tool(tools, "pdm_get_latest", json!({"path": dxf_path.as_str()}))?;
    let stem = dxf_path.stem();
    let folder = dxf_path.as_str().rsplit_once('/').map_or("", |(folder, _)| folder);
    for name in pdm_agent_core::cam::nest_sidecar_names(stem) {
        let text = if folder.is_empty() { name } else { format!("{folder}/{name}") };
        let sidecar = ProjectPath::new(&text)?;
        if tools.workspace.server().find(&sidecar).map_err(|e| e.to_string())?.is_some() {
            tool(tools, "pdm_get_latest", json!({"path": sidecar.as_str()}))?;
        }
    }
    Ok(())
}

fn router_out(tools: &PdmTools<'_, '_>, given: Option<&str>) -> Result<String, Stop> {
    let name = match given {
        Some(out) => out.to_owned(),
        None => {
            let ext = tools.program_extension.as_deref().ok_or("set program_extension in the agent settings of this CAM runner (a top-level key, for example program_extension = \"sbp\")")?;
            format!("program.{}", ext.trim_start_matches('.'))
        }
    };
    pdm_agent_core::cam::plain_program_name(&name).map_err(|e| e.to_string())?;
    if let Some(why) = refused_program_extension(&name, tools.program_extension.as_deref()) {
        return Err(why.into());
    }
    Ok(name)
}

fn router_plan(tools: &mut PdmTools<'_, '_>, job: &AgentJob, router: &RouterRequest) -> Result<Value, Stop> {
    let cfg = tools.cam_jobs_dir.clone().ok_or("no cam_jobs_dir in the agent's configuration")?;
    let nest = tools.workspace.server().nest(&router.nest).map_err(|e| e.to_string())?;
    let index = nest.sheets.iter().position(|i| *i == router.sheet_index).ok_or("the nest does not have that sheet")?;
    if nest.status != "completed" || !nest.sheet_mounts.get(index).and_then(Option::as_ref).is_some_and(|mount| mount.enough_room && !mount.holes.is_empty()) {
        return Err("the nest sheet needs a completed mounting-hole layout".into());
    }
    let number = router.sheet_index + 1;
    let name = crate::mcp_server::plain_folder_name(&nest.name, &nest.id);
    let folder = format!("{cfg}/Nests/{name}");
    let dxf = ProjectPath::new(&format!("{folder}/Sheet {number}.dxf"))?;
    if tools.workspace.server().find(&dxf).map_err(|e| e.to_string())?.is_none() {
        tools.change_tool("pdm_nest_sheet_pull", &json!({"nest": nest.id, "sheet": number}), Caller::User)
            .ok_or("the runner cannot pull the nest")??;
    }
    sync_sheet(tools, &dxf)?;
    let local = tools.workspace.local_path(&dxf);
    let side = pdm_agent_camcraft::sheet::nest_sidecar(&local).ok_or("the sheet's nest sidecar could not be read")?;
    if side.nest != nest.id || side.sheet != number {
        return Err(format!("{dxf} belongs to a different nest; give this nest a distinct name before pulling it").into());
    }
    let original = tools.workspace.server().nest_sheet_dxf(&nest.id, router.sheet_index).map_err(|e| e.to_string())?;
    if std::fs::read(&local).map_err(|e| e.to_string())? != original {
        return Err(format!("{dxf} has changed since the nest was generated").into());
    }
    let features = tools.read_tool("pdm_cam_sheet_features", &json!({"dxf": dxf.as_str()}))
        .ok_or("the runner cannot read the sheet's features")??;
    let operations = router_operations(&features, router)?;
    let stem = router_base_name(&name, number, &job.id, tools.program_extension.as_deref())?;
    let base = format!("{folder}/{stem}.camproj");
    let mut plan = json!({
        "dxf": dxf.as_str(), "job": base, "mode": "router_3_stage", "operations": operations,
    });
    if let Some(material) = &router.material {
        plan["material"] = json!(material);
    }
    Ok(plan)
}

/// The base file stem of a router job: `<nest name> Sheet <number> <job id>`. The stage jobs and
/// their programs take their names from it. When `ext` is given, each stage program name must be
/// a plain program name of at most 120 characters, so a long nest name is refused before the build.
fn router_base_name(
    name: &str,
    number: u32,
    job_id: &str,
    ext: Option<&str>,
) -> Result<String, String> {
    let stem = format!("{name} Sheet {number} {job_id}");
    if let Some(ext) = ext {
        let ext = ext.trim_start_matches('.');
        for stage in pdm_agent_core::cam::ROUTER_STAGES {
            let program = format!("{stem}-{stage}.{ext}");
            if pdm_agent_core::cam::plain_program_name(&program).is_err() {
                return Err(format!(
                    "the router program name {program:?} would be {} characters, and a program name has at most 120; give the nest a shorter name",
                    program.len()
                ));
            }
        }
    }
    Ok(stem)
}

fn router_operations(features: &Value, router: &RouterRequest) -> Result<Vec<Value>, String> {
    let chains = features["chains"].as_array().ok_or("the feature read has no contours")?;
    let diameter = features["tools"].as_array().into_iter().flatten()
        .find(|tool| tool["name"].as_str() == Some(router.inside_tool.as_str()))
        .and_then(|tool| tool["diameter"].as_f64());
    let mut groups: std::collections::BTreeMap<(&str, &str, String), Vec<String>> = Default::default();
    for chain in chains {
        let layer = chain["layer"].as_str().ok_or("a contour has no layer")?.to_ascii_uppercase();
        let id = chain["id"].as_str().ok_or("a contour has no id")?.to_string();
        let (kind, tool) = match layer.as_str() {
            "MOUNT" => ("mount_holes", router.mount_tool.as_str()),
            "OUTLINE" => ("cut_out", router.outside_tool.as_str()),
            "THROUGH" if diameter.zip(chain["circle_diameter"].as_f64()).is_some_and(|(t, d)| d <= 2.0 * t) => ("holes", router.inside_tool.as_str()),
            "THROUGH" => ("inside_cut_out", router.inside_tool.as_str()),
            label if label.starts_with("DEPTH_") => ("pocket", router.inside_tool.as_str()),
            _ => return Err(format!("contour {id} on {layer} has no router program")),
        };
        groups.entry((kind, tool, layer)).or_default().push(id);
    }
    Ok(groups
        .into_iter()
        .map(|((kind, tool, _), chains)| {
            let mut op = json!({"kind": kind, "tool": tool, "chains": chains});
            if kind == "inside_cut_out" {
                // An explicit hold from the queue stands; without one the shop's
                // hold settings decide when the plan is built.
                if let Some(hold) = &router.inside_hold {
                    op["hold"] = json!(hold);
                }
            }
            op
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::mcp_server::DenyAll;
    use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus, Operation};
    use pdm_agent_core::fsutil::set_read_only;
    use pdm_agent_core::registry::Registry;
    use pdm_agent_core::server::{Holder, MemoryServer};
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    fn p(s: &str) -> ProjectPath {
        ProjectPath::new(s).unwrap()
    }

    fn pe() -> Holder {
        Holder { user: "pe".into(), host: "PC3".into() }
    }

    fn runner_cfg() -> RunnerConfig {
        RunnerConfig { pool: "cam".into(), kinds: vec![BUILD.into(), SHEET.into()], every_seconds: 15, lease_seconds: 1800 }
    }

    fn quiet(_: &str) {}

    /// Builds a job file, lists a post and a machine for it, and posts by writing a program. Each
    /// call it gets is logged in `calls`.
    struct ShopCam {
        info: ConnectorInfo,
        template: PathBuf,
        post: PathBuf,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Connector for ShopCam {
        fn info(&self) -> &ConnectorInfo {
            &self.info
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            [Operation::CamBuildJob, Operation::CamPost, Operation::CamJobFiles, Operation::CamTemplateTools].into_iter().collect()
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
        fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
            self.calls.lock().unwrap().push(op.to_string());
            match op {
                Operation::CamBuildJob => {
                    std::fs::write(args["job"].as_str().unwrap(), b"job").unwrap();
                    Ok(json!({"template": self.template.display().to_string()}))
                }
                Operation::CamJobFiles => Ok(json!({
                    "format": 78,
                    "posts": [{"setup": null, "kind": "file", "path": self.post.display().to_string()}],
                    "machines": [{"setup": null, "label": "Router.mch", "embedded": true}],
                    "problems": []
                })),
                Operation::CamPost => {
                    std::fs::write(args["out"].as_str().unwrap(), b"G0 X0").unwrap();
                    Ok(json!({"posted": args["out"]}))
                }
                Operation::CamTemplateTools => Ok(json!({"tools": [{"name": "1/4 Compression", "diameter": 6.35}]})),
                other => panic!("{other} wasn't expected"),
            }
        }
    }

    /// A server with one checked-in piece, `Parts/Box.sc`.
    fn bed(server: &MemoryServer) {
        server.add(&p("Parts/Box.sc"), b"box v1", &pe(), &[]).unwrap();
    }

    /// Runs `f` with the agent's tools for the bed: the shop files checked in, the CAM folder `CAM`
    /// and the shop folder `Shop`.
    fn with_tools<R>(root: &Path, server: &MemoryServer, f: impl FnOnce(&mut PdmTools<'_, '_>) -> R) -> R {
        with_tools_logged(root, server, Arc::new(Mutex::new(Vec::new())), f)
    }

    /// As [`with_tools`], with the connector's calls logged in `calls`.
    fn with_tools_logged<R>(root: &Path, server: &MemoryServer, calls: Arc<Mutex<Vec<String>>>, f: impl FnOnce(&mut PdmTools<'_, '_>) -> R) -> R {
        let mut ws = Workspace::open(root, server, pe()).unwrap();
        std::fs::create_dir_all(root.join("Shop")).unwrap();
        for (file, bytes) in [("Shop/Router.camproj", &b"template"[..]), ("Shop/Router.cps", b"post v1")] {
            let path = p(file);
            // Checked in by the first use of this server. A later use only adds the agent's tools.
            if !ws.local_path(&path).exists() {
                std::fs::write(ws.local_path(&path), bytes).unwrap();
                ws.add(&path).unwrap();
            }
        }
        let cam = ShopCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            template: root.join("Shop").join("Router.camproj"),
            post: root.join("Shop").join("Router.cps"),
            calls,
        };
        let mut reg = Registry::new(vec![Box::new(cam)]);
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(DenyAll),
            cam_jobs_dir: Some(p("CAM")),
            shop_dir: Some(p("Shop")),
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: pdm_agent_core::config::RebuiltBodies::Warn,
            cam_pool: Some("cam".into()),
            program_extension: None,
        };
        f(&mut tools)
    }

    #[test]
    fn a_build_payload_is_checked_field_by_field() {
        let good = json!({"piece": "Parts/Box.sc", "item_id": "i1", "version_id": "v1", "version": 2, "sha256": "ab", "post": true, "out": "Box.sbp"});
        let parsed = build_payload(&good).unwrap();
        assert_eq!((parsed.piece.as_str(), parsed.version, parsed.out.as_deref()), ("Parts/Box.sc", 2, Some("Box.sbp")));
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().remove("sha256");
        assert_eq!(build_payload(&missing).unwrap_err(), "`sha256` is missing");
        let mut wrong = good.clone();
        wrong["version"] = json!("2");
        assert_eq!(build_payload(&wrong).unwrap_err(), "`version` must be a whole number");
        let mut flag = good.clone();
        flag["post"] = json!("yes");
        assert_eq!(build_payload(&flag).unwrap_err(), "`post` must be true or false");
        let mut no_out = good.clone();
        no_out["out"] = Value::Null;
        assert_eq!(build_payload(&no_out).unwrap_err(), "`out` is required when `post` is true, such as Plate.sbp");
        for bad in ["Sub/Box.sbp", "Sub\\Box.sbp"] {
            let mut slash = good.clone();
            slash["out"] = json!(bad);
            assert!(build_payload(&slash).unwrap_err().contains("must be a file name, not a path"), "{bad}");
        }
        assert!(build_payload(&json!("Parts/Box.sc")).is_err());
        let mut bad_piece = good.clone();
        bad_piece["piece"] = json!("../Box.sc");
        assert!(build_payload(&bad_piece).unwrap_err().starts_with("`piece`"));
        let mut no_post = good.clone();
        no_post["post"] = json!(false);
        no_post["out"] = Value::Null;
        assert!(build_payload(&no_post).unwrap().out.is_none());
    }

    #[test]
    fn a_sheet_payload_is_checked_field_by_field() {
        let plan = json!({"dxf": "CAM/Nests/Panel/Sheet 1.dxf", "job": "CAM/Sheets/Sheet 1/Sheet 1.camproj", "operations": []});
        let good = json!({"plan": plan, "post": false});
        assert_eq!(sheet_payload(&good).unwrap().plan, plan);
        assert_eq!(sheet_payload(&json!({"post": false})).unwrap_err(), "`plan` is missing");
        assert_eq!(sheet_payload(&json!({"plan": [], "post": false})).unwrap_err(), "`plan` must be an object");
        let mut no_dxf = good.clone();
        no_dxf["plan"].as_object_mut().unwrap().remove("dxf");
        assert_eq!(sheet_payload(&no_dxf).unwrap_err(), "plan: `dxf` is missing");
        let mut no_ops = good.clone();
        no_ops["plan"]["operations"] = json!("holes");
        assert_eq!(sheet_payload(&no_ops).unwrap_err(), "plan: `operations` must be a list");
        assert_eq!(sheet_payload(&json!({"plan": plan, "post": true})).unwrap_err(), "`out` is required when `post` is true, such as Plate.sbp");
        assert!(sheet_payload(&json!({"plan": plan, "post": true, "out": "A/B.sbp"})).is_err());
        assert_eq!(sheet_payload(&json!({"plan": plan, "post": true, "out": "Sheet 1.sbp"})).unwrap().out.as_deref(), Some("Sheet 1.sbp"));
    }

    #[test]
    fn the_pool_comes_from_the_flag_then_the_configuration_then_fails() {
        assert_eq!(pick_pool(Some("shop"), Some("cam")).unwrap(), "shop");
        assert_eq!(pick_pool(None, Some("cam")).unwrap(), "cam");
        assert!(pick_pool(None, None).unwrap_err().contains("runner_pool"));
        assert!(pick_pool(Some("Shop Pool"), None).is_err());
    }

    #[test]
    fn a_server_without_agent_jobs_refuses_the_queue_in_words() {
        let server = MemoryServer::new();
        assert!(check_offer(&server).is_ok());
        server.set_agent_jobs(false);
        assert_eq!(check_offer(&server).unwrap_err(), "this PDM server cannot queue CAM jobs; build the job here with cam-push");
    }

    #[test]
    fn a_queued_build_is_kept_and_reads_its_status_from_the_server() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        with_tools(root.path(), &server, |tools| {
            let job = queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), Some("Box.sbp")).unwrap();
            assert_eq!((job.kind.as_str(), job.pool.as_str(), job.status.as_str()), (BUILD, "cam", "queued"));
            assert_eq!(job.payload["post"], json!(true));
            assert_eq!(job.payload["version"], json!(1));
            let kept = load(root.path()).unwrap();
            assert_eq!(kept.len(), 1);
            assert_eq!((kept[0].id.as_str(), kept[0].what.as_str()), (job.id.as_str(), "Parts/Box.sc"));
            let read = read_all(&server, root.path()).unwrap();
            assert_eq!(read[0].1.as_ref().unwrap().status, "queued");
            assert!(queue_build(tools.workspace, "cam", &p("Parts/Missing.sc"), None).unwrap_err().contains("isn't in the PDM"));
        });
    }

    #[test]
    fn the_queued_list_keeps_the_newest_hundred() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..(KEEP + 3) {
            remember(root.path(), QueuedJob { id: format!("j{n}"), kind: BUILD.into(), pool: "cam".into(), what: "A.sc".into(), queued_at: now(), status: "queued".into() }).unwrap();
        }
        let kept = load(root.path()).unwrap();
        assert_eq!(kept.len(), KEEP);
        assert_eq!(kept[0].id, "j3");
        assert_eq!(kept.last().unwrap().id, format!("j{}", KEEP + 2));
    }

    #[test]
    fn a_runner_build_posts_and_the_engineer_sees_one_note() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        with_tools(root.path(), &server, |tools| {
            queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), Some("Box.sbp")).unwrap();
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "done", "{}", done.last_error);
            assert_eq!(done.claimed_by.as_deref(), Some("agent"));
            let result = done.result.clone().unwrap();
            assert_eq!(result["job"], "CAM/Parts/Box/Box.camproj", "{result}");
            assert_eq!(result["posted"][0]["name"], "Box.sbp");
            assert_eq!(result["version"], 1);
            assert_eq!(result["workstation"], "PC3");
            assert!(result["records"]["waiting"].is_number(), "{result}");
            assert!(!server.cam_records().is_empty(), "the CAM records reached the server");
            assert_eq!(done.progress, Some(90));
            // Nothing else waits: the next ask gets none.
            assert!(claim(tools.workspace.server(), &runner_cfg()).unwrap().is_none());
            // The engineer's side: one note for the finished job, then none.
            let root_path = tools.workspace.root().to_path_buf();
            let first = finished(&server, &root_path).unwrap();
            assert_eq!(first.len(), 1);
            let note = note_for(&first[0].0, &first[0].1);
            assert!(!note.warning);
            assert_eq!(note.text, "The CAM job for Parts/Box.sc is done on agent. Posted: Box.sbp.");
            assert!(finished(&server, &root_path).unwrap().is_empty());
        });
    }

    #[test]
    fn a_newer_version_fails_the_build_and_says_so() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        let item = server.find(&p("Parts/Box.sc")).unwrap().unwrap();
        let v1 = item.current.id.clone();
        with_tools(root.path(), &server, |tools| {
            queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), None).unwrap();
        });
        server.check_out(&item.id, &pe()).unwrap();
        server.check_in(&item.id, &v1, b"box v2", &pe(), &[], false).unwrap();
        with_tools(root.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "failed");
            assert_eq!(done.last_error, "the piece has a newer version (2) than the queued one (1); queue it again");
            let note = note_for(&QueuedJob { id: done.id.clone(), kind: BUILD.into(), pool: "cam".into(), what: "Parts/Box.sc".into(), queued_at: now(), status: "failed".into() }, &done);
            assert!(note.warning);
        });
    }

    #[test]
    fn a_cancelled_running_job_ends_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        with_tools(root.path(), &server, |tools| {
            let queued = queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), None).unwrap();
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            assert_eq!(claimed.id, queued.id);
            server.cancel_job(&claimed.id).unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "cancelled");
            assert!(server.cam_records().is_empty(), "no build ran after the end was asked");
        });
    }

    #[test]
    fn a_program_name_with_a_model_type_is_refused_when_queued() {
        let good = json!({"piece": "Parts/Box.sc", "item_id": "i1", "version_id": "v1", "version": 2, "sha256": "ab", "post": true, "out": "Box.sbp"});
        for bad in ["Box.sc", "Box.STEP", "Box.camproj", "Box.dxf", "Box.json"] {
            let mut named = good.clone();
            named["out"] = json!(bad);
            let why = build_payload(&named).unwrap_err();
            assert!(why.contains("the agent keeps"), "{bad}: {why}");
        }
    }

    #[test]
    fn a_bad_payload_fails_the_job_with_the_field_named() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        server.queue_job(BUILD, "cam", &json!({"piece": "Parts/Box.sc", "post": false})).unwrap();
        with_tools(root.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "failed");
            assert_eq!(done.last_error, "`item_id` is missing");
        });
    }

    #[test]
    fn a_runner_runs_only_the_cam_tools() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        with_tools(root.path(), &server, |tools| {
            let refused = tool(tools, "pdm_add", json!({"path": "A.sc"})).unwrap_err();
            assert_eq!(refused, "this runner does not run pdm_add");
            assert!(tool(tools, "pdm_cam_post", json!({})).is_err(), "the tool runs, and its own checks refuse");
        });
    }

    #[test]
    fn a_sheet_job_with_no_plan_fails_before_any_tool() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        server.queue_job(SHEET, "cam", &json!({"post": false})).unwrap();
        with_tools(root.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!((done.status.as_str(), done.last_error.as_str()), ("failed", "`plan` is missing"));
        });
    }

    #[test]
    fn a_server_with_no_agent_jobs_gives_the_runner_nothing_to_claim() {
        let server = MemoryServer::new();
        server.set_agent_jobs(false);
        assert!(matches!(claim(&server, &runner_cfg()), Err(ServerError::NoRoute(_))));
    }

    #[test]
    fn the_queued_list_shows_a_server_that_cannot_be_reached_as_such() {
        let q = QueuedJob { id: "j1".into(), kind: BUILD.into(), pool: "cam".into(), what: "Parts/Box.sc".into(), queued_at: "t".into(), status: "queued".into() };
        assert_eq!(describe(&q, None), "j1  cam.build  Parts/Box.sc  pool cam  queued (server not reached)");
    }

    /// Builds a sheet job: its job file, a template that is a shop file, and one post, also a shop file.
    struct SheetCam {
        info: ConnectorInfo,
        shop_file: PathBuf,
    }

    impl Connector for SheetCam {
        fn info(&self) -> &ConnectorInfo {
            &self.info
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            [Operation::CamBuildSheetJob, Operation::CamJobFiles].into_iter().collect()
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
        fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
            match op {
                Operation::CamBuildSheetJob => {
                    let job = PathBuf::from(args["plan"]["job"].as_str().unwrap());
                    std::fs::create_dir_all(job.parent().unwrap()).unwrap();
                    std::fs::write(&job, b"job").unwrap();
                    Ok(json!({"template": self.shop_file.display().to_string()}))
                }
                Operation::CamJobFiles => Ok(json!({
                    "format": 78,
                    "posts": [{"setup": null, "kind": "file", "path": self.shop_file.display().to_string()}],
                    "machines": [{"setup": null, "label": "Router.mch", "embedded": true}],
                    "problems": []
                })),
                other => panic!("{other} wasn't expected"),
            }
        }
    }

    /// The agent's tools on a CAM PC with an empty root: shop folder `Shop`, CAM folder `CAM`. No
    /// shop file is checked in here; the runner brings them in.
    fn cam_pc_tools<R>(root: &Path, server: &MemoryServer, f: impl FnOnce(&mut PdmTools<'_, '_>) -> R) -> R {
        let holder = Holder { user: "cam".into(), host: "CAM1".into() };
        let mut ws = Workspace::open(root, server, holder).unwrap();
        let cam = SheetCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            shop_file: root.join("Shop").join("a.post"),
        };
        let mut reg = Registry::new(vec![Box::new(cam)]);
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(DenyAll),
            cam_jobs_dir: Some(p("CAM")),
            shop_dir: Some(p("Shop")),
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: pdm_agent_core::config::RebuiltBodies::Warn,
            cam_pool: Some("cam".into()),
            program_extension: None,
        };
        f(&mut tools)
    }

    /// Writes a file in the local root and puts it under the PDM.
    fn put_file(ws: &mut Workspace<'_>, file: &str, bytes: &[u8]) {
        let path = p(file);
        std::fs::create_dir_all(ws.local_path(&path).parent().unwrap()).unwrap();
        std::fs::write(ws.local_path(&path), bytes).unwrap();
        ws.add(&path).unwrap();
    }

    #[test]
    fn a_router_base_name_starts_with_the_nest_name() {
        let id = "3f2c9a1e-7b4d-4c8e-9a1f-0123456789ab";
        for ext in [Some("sbp"), Some(".sbp"), None] {
            assert_eq!(
                router_base_name("PRO-1 3-4in", 1, id, ext).unwrap(),
                format!("PRO-1 3-4in Sheet 1 {id}")
            );
        }
    }

    #[test]
    fn a_nest_name_that_makes_a_program_name_too_long_is_refused() {
        let id = "3f2c9a1e-7b4d-4c8e-9a1f-0123456789ab";
        let long = "N".repeat(90);
        let why = router_base_name(&long, 1, id, Some("sbp")).unwrap_err();
        assert!(why.contains("at most 120"), "{why}");
        assert!(
            router_base_name(&long, 1, id, None).is_ok(),
            "no type, no length check"
        );
    }

    #[test]
    fn a_queued_sheet_plan_keeps_project_paths() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        with_tools(root.path(), &server, |tools| {
            let dxf = tools.workspace.local_path(&p("CAM/Nests/N1/Sheet 1.dxf")).display().to_string();
            let job = tools.workspace.local_path(&p("CAM/Nests/N1/Sheet 1/Sheet 1.camproj")).display().to_string();
            let plan = json!({"dxf": dxf, "job": job, "operations": []});
            queue_sheet(tools.workspace, "cam", plan, None).unwrap();
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            assert_eq!(claimed.payload["plan"]["dxf"], "CAM/Nests/N1/Sheet 1.dxf", "{}", claimed.payload);
            assert_eq!(claimed.payload["plan"]["job"], "CAM/Nests/N1/Sheet 1/Sheet 1.camproj", "{}", claimed.payload);
            let kept = load(root.path()).unwrap();
            assert_eq!(kept[0].what, "CAM/Nests/N1/Sheet 1/Sheet 1.camproj");
        });
    }

    #[test]
    fn a_sheet_job_on_an_empty_cam_pc_brings_in_the_shop_and_the_nest_file() {
        let engineer = tempfile::tempdir().unwrap();
        let cam_pc = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let nest = pdm_agent_core::cam::nest_sidecar_names("Sheet 1")[0].clone();
        let mut ws_a = Workspace::open(engineer.path(), &server, pe()).unwrap();
        put_file(&mut ws_a, "Shop/a.post", b"post");
        put_file(&mut ws_a, "CAM/Nests/N1/Sheet 1.dxf", b"dxf");
        put_file(&mut ws_a, &format!("CAM/Nests/N1/{nest}"), b"{\"name\": \"N1\"}");
        let dxf = ws_a.local_path(&p("CAM/Nests/N1/Sheet 1.dxf")).display().to_string();
        let job = ws_a.local_path(&p("CAM/Nests/N1/Sheet 1/Sheet 1.camproj")).display().to_string();
        let queued = queue_sheet(&ws_a, "cam", json!({"dxf": dxf, "job": job, "operations": []}), None).unwrap();
        cam_pc_tools(cam_pc.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            assert_eq!(claimed.id, queued.id);
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "done", "{}", done.last_error);
        });
        assert_eq!(std::fs::read(cam_pc.path().join("Shop/a.post")).unwrap(), b"post");
        assert_eq!(std::fs::read(cam_pc.path().join("CAM/Nests/N1/Sheet 1.dxf")).unwrap(), b"dxf");
        assert!(cam_pc.path().join("CAM/Nests/N1").join(&nest).is_file(), "the nest file came in");
    }

    #[test]
    fn an_existing_job_with_two_cam_jobs_is_not_refreshed() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        let calls = Arc::new(Mutex::new(Vec::new()));
        with_tools_logged(root.path(), &server, Arc::clone(&calls), |tools| {
            tool(tools, "pdm_cam_push", json!({"path": "Parts/Box.sc"})).unwrap();
            // A second CAM job of the same piece, as the records keep it.
            let mut records = CamRecords::load(root.path()).unwrap();
            let first = records.of_piece(&p("Parts/Box.sc"))[0].clone();
            let mut second = first.clone();
            second.job = p("CAM/Parts/Box/Second.camproj");
            second.model = p("CAM/Parts/Box/Second.sc");
            records.jobs.insert(second.job.key(), second);
            records.save(root.path()).unwrap();
            queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), Some("Box.sbp")).unwrap();
            calls.lock().unwrap().clear();
            // A refresh would put the checked-in copy back over this change.
            let model = first.model.to_local(root.path());
            set_read_only(&model, false).unwrap();
            std::fs::write(&model, b"changed here").unwrap();
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "failed", "{}", done.last_error);
            assert_eq!(done.last_error, "Parts/Box.sc has 2 CAM jobs on the CAM PC. Refresh and post one of them by hand.");
            assert!(calls.lock().unwrap().is_empty(), "the connector was called: {:?}", calls.lock().unwrap());
            assert_eq!(std::fs::read(&model).unwrap(), b"changed here", "the model was refreshed");
        });
    }

    #[test]
    fn a_checked_out_shop_file_is_skipped_and_listed() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        with_tools(root.path(), &server, |tools| {
            tools.workspace.check_out(&p("Shop/Router.cps")).unwrap();
            queue_build(tools.workspace, "cam", &p("Parts/Box.sc"), None).unwrap();
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "done", "{}", done.last_error);
            let result = done.result.clone().unwrap();
            assert_eq!(result["shop_checked_out"], json!(["Shop/Router.cps"]), "{result}");
        });
    }

    #[test]
    fn a_queued_job_the_server_lost_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        remember(root.path(), QueuedJob { id: "gone".into(), kind: BUILD.into(), pool: "cam".into(), what: "Parts/Box.sc".into(), queued_at: now(), status: "queued".into() }).unwrap();
        assert!(read_all(&server, root.path()).unwrap().is_empty());
        assert!(load(root.path()).unwrap().is_empty(), "the kept list still has the job");
        assert!(listing(&server, root.path()).unwrap().as_array().unwrap().is_empty());
        assert!(finished(&server, root.path()).unwrap().is_empty());
    }

    #[test]
    fn a_sheet_job_whose_dxf_is_not_in_the_pdm_fails_and_says_so() {
        let cam_pc = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let plan = json!({"dxf": "CAM/Nests/N9/Missing.dxf", "job": "CAM/Nests/N9/Missing/Missing.camproj", "operations": []});
        server.queue_job(SHEET, "cam", &json!({"plan": plan, "post": false})).unwrap();
        cam_pc_tools(cam_pc.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg()).unwrap().unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "failed");
            assert!(done.last_error.contains("isn't in the PDM"), "{}", done.last_error);
        });
    }

    #[test]
    fn a_router_job_without_a_program_extension_names_the_top_level_key() {
        let cam_pc = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let router = json!({"nest": "0a1b2c3d-0000-4000-8000-000000000000", "sheet_index": 0, "mount_tool": "m", "inside_tool": "i", "outside_tool": "o"});
        server
            .queue_job(SHEET, "cam", &json!({"router": router}))
            .unwrap();
        cam_pc_tools(cam_pc.path(), &server, |tools| {
            let claimed = claim(tools.workspace.server(), &runner_cfg())
                .unwrap()
                .unwrap();
            let done = run_claimed(tools, &runner_cfg(), &claimed, &quiet).unwrap();
            assert_eq!(done.status, "failed");
            assert!(
                done.last_error
                    .contains("program_extension in the agent settings"),
                "{}",
                done.last_error
            );
            assert!(
                !done.last_error.contains("cam.program_extension"),
                "{}",
                done.last_error
            );
        });
    }

    #[test]
    fn a_runner_report_reads_the_template_tools_once_and_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        bed(&server);
        let calls = Arc::new(Mutex::new(Vec::new()));
        with_tools_logged(dir.path(), &server, calls.clone(), |tools| {
            let mut report = RunnerReport::default();
            let reads = || calls.lock().unwrap().iter().filter(|c| *c == "cam_template_tools").count();
            report.send_when_due(tools, &runner_cfg()).unwrap();
            assert_eq!(report.tools, Some(json!([{"name": "1/4 Compression", "diameter": 6.35}])));
            // Each report after that sends the tools it has: a read starts CamCraft.
            report.sent = None;
            report.send_when_due(tools, &runner_cfg()).unwrap();
            assert!(report.sent.is_some());
            assert_eq!(reads(), 1);
        });
    }

    #[test]
    fn router_operations_group_the_contours_and_leave_inside_cut_out_hold_to_the_shop() {
        let features = json!({
            "chains": [
                {"id": "m1", "layer": "MOUNT"},
                {"id": "o1", "layer": "OUTLINE"},
                {"id": "h1", "layer": "THROUGH", "circle_diameter": 8.0},
                {"id": "s1", "layer": "THROUGH"},
                {"id": "d1", "layer": "DEPTH_6.35"},
            ],
            "tools": [{"name": "inside", "diameter": 6.0}],
        });
        let router = RouterRequest { nest: "n".into(), sheet_index: 0, mount_tool: "mount".into(), inside_tool: "inside".into(), outside_tool: "outside".into(), inside_hold: None, material: None };
        let ops = router_operations(&features, &router).unwrap();
        let by_kind = |kind| ops.iter().find(|op| op["kind"] == kind).cloned().unwrap_or_else(|| panic!("no {kind} operation in {ops:?}"));
        // The 8 mm THROUGH circle is wider than twice the 6 mm tool, so it is a hole, not a cut-out.
        assert_eq!(by_kind("holes")["chains"], json!(["h1"]));
        assert!(by_kind("holes").get("hold").is_none(), "only a cut-out takes a hold");
        // No hold is named: the shop's hold settings decide when the plan is built.
        assert_eq!(by_kind("inside_cut_out")["chains"], json!(["s1"]));
        assert!(by_kind("inside_cut_out").get("hold").is_none());
        assert_eq!(by_kind("mount_holes")["chains"], json!(["m1"]));
        assert_eq!(by_kind("cut_out")["chains"], json!(["o1"]));
        assert_eq!(by_kind("pocket")["chains"], json!(["d1"]));
        let bad = json!({"chains": [{"id": "x", "layer": "FOO"}], "tools": []});
        assert!(router_operations(&bad, &router).unwrap_err().contains("has no router program"));
        // An explicit hold stands.
        let mut held = RouterRequest { nest: "n".into(), sheet_index: 0, mount_tool: "mount".into(), inside_tool: "inside".into(), outside_tool: "outside".into(), inside_hold: Some("vacuum".into()), material: None };
        let ops = router_operations(&features, &held).unwrap();
        assert_eq!(ops.iter().find(|op| op["kind"] == "inside_cut_out").map(|op| op["hold"].clone()), Some(json!("vacuum")));
        held.inside_hold = Some("tabs".into());
        let ops = router_operations(&features, &held).unwrap();
        assert_eq!(ops.iter().find(|op| op["kind"] == "inside_cut_out").map(|op| op["hold"].clone()), Some(json!("tabs")));
    }
}
