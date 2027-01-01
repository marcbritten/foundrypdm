//! PDM background worker: polls the Postgres-backed job queue and executes jobs.
//!
//! Job kinds:
//! - `design.analyze` downloads the committed blob and runs `solvecraft-cli eval`
//!   to extract geometry measurements, storing them on the file version (CAD files
//!   the CLI opens directly; anything else is recorded as skipped).
//! - `preview.render` produces a PNG thumbnail of **any** CAD file the commit
//!   holds: designs, STEP/IGES, FreeCAD/Rhino/Inventor and meshes open straight
//!   through `solvecraft-cli snapshot`; B-rep formats the CLI reads only as a
//!   conversion (SolidWorks, CATIA, …) are restated to STEP with
//!   `solvecraft-cli convert` first, then snapshotted. The PNG is stored as a
//!   content-addressed blob and its SHA-256 is recorded on the file version.
//!   A file the CLI cannot open at all records a clear reason on the version
//!   (`thumbnail_error`) instead of dead-lettering; non-CAD files keep a clean
//!   "no preview" state.
//! - `preview.model` exports the committed blob as an OBJ mesh through
//!   `solvecraft-cli run --in <file> --out <model.obj>` (the engine's
//!   `file.export`), content-addressed like thumbnails, with the SHA-256, size
//!   and format recorded on the file version (`model_*`). The portal's Preview
//!   tab renders it in a WebGL viewer with orbit/pan/zoom and a dimensions
//!   panel. Same failure rules as `preview.render`: a refused file records
//!   `model_error`, non-CAD files stay clean, a missing CLI skips.
//! - `cad.convert` restates convertible CAD as a stored STEP (see `convert_cad`).
//! - `cad.solidcraft` saves a native `.sc` design beside its source version:
//!   Dutchman (the release the org's settings reference — newest stable,
//!   nightly or a pinned tag such as the Onshape-preview builds — pulled on
//!   demand when the binary is missing or stale) decodes the native formats —
//!   Fusion, Inventor, SolidWorks, FreeCAD, CATIA, Rhino, Creo View, ACIS,
//!   STEP, Onshape bundles — into a design with editable feature history where
//!   it maps; the SolidCraft CLI restates the remainder (meshes, IGES) without
//!   history (see `convert_to_solidcraft`).
//! - `onshape.import` fetches an Onshape Part Studio into the vault as an
//!   `.onshape-bundle` version via `dutchman onshape fetch` with the org's
//!   Onshape keys, then enqueues the `cad.solidcraft` conversion (see
//!   `onshape_import`).
//! - `drawing.pdf` makes one PDF per drawing of a release, with the release
//!   data in the title block, from a copy in memory (see `drawing_pdf`).
//!
//! Unknown job kinds are marked done (stub) so enqueued follow-up work cannot
//! jam the queue.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pdm_core::{Job, PdmError};
use sqlx::PgPool;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use uuid::Uuid;

use pdm_storage::BlobStore;

mod drawing_pdf;

/// The job kinds a worker can claim. `PDM_WORKER_KINDS` entries outside this
/// list are a spelling mistake — nothing would ever claim them — so the worker
/// says so at start. (`onshape.folder-sync` is a job kind too, but the API
/// process runs it; no worker claims it.)
const CLAIMABLE_KINDS: &[&str] = &[
    "design.analyze",
    "preview.render",
    "preview.model",
    "cad.convert",
    "cad.solidcraft",
    "sheet.flat-pattern",
    "onshape.import",
    "laser.nest",
    "drawing.pdf",
];
const API_RUN_KINDS: &[&str] = &["onshape.folder-sync"];

/// How long a worker may go without a registry beat before another worker
/// puts its running jobs back in the queue (`pdm_db::settle_stale_worker_jobs`
/// treats a minute without a beat as gone). The beat goes on this timer
/// instead of every poll, so a poll-second does not write the database.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(20);

/// The machine's name for the registry: the `HOSTNAME` environment variable,
/// else the kernel's hostname — what `hostname(1)` prints, and what a shell
/// or container does not always export as `HOSTNAME`. `None` only where
/// neither exists; the caller then falls back to `worker`.
fn default_hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

/// Configuration for the worker loop.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Poll interval between queue checks.
    pub poll_interval: Duration,
    /// Maximum number of jobs claimed per poll.
    pub batch_size: i64,
    /// Maximum number of this worker's jobs running at once when the host has
    /// not saved a limit (`PDM_WORKER_CONCURRENCY`, default 2). The limit is
    /// per worker: every worker runs up to it, so a remote worker adds
    /// capacity. A saved host setting replaces this on each poll.
    pub concurrency: usize,
    /// CPU cores one task may use. `0` means no limit. A saved host setting
    /// replaces this on each poll (`WorkerConfig::cpu_cores` on the clone
    /// handed to a job).
    pub cpu_cores: u32,
    /// Path to the `solvecraft-cli` binary; if `None`, `design.analyze` and
    /// `preview.render` jobs are marked done with a `skipped` note instead of
    /// failing.
    pub solve_cli: Option<String>,
    /// Path to the `dutchman` binary (native CAD → SolidCraft with feature
    /// history); unset → `PDM_DUTCHMAN_CLI`'s default location, which the PDM
    /// pulls from the newest GitHub release on demand when missing.
    pub dutchman_cli: Option<String>,
    /// Wall-clock limit for one Dutchman conversion (feature-tree rebuilds and
    /// history verification are slower than a CLI restate).
    pub dutchman_timeout: Duration,
    /// Wall-clock limit for one SolidCraft CLI run of a release drawing
    /// (`drawing.pdf`: one run to read the drawing, one to export it). A run
    /// past the limit fails that drawing (`PDM_DRAWING_PDF_TIMEOUT_SECS`,
    /// default 300).
    pub drawing_pdf_timeout: Duration,
    /// Path to the pinned `sparrow` nesting binary; unset → laser.nest jobs
    /// fail explicitly (an absent engine must not fake a layout).
    pub sparrow_cli: Option<String>,
    /// Router layers (`PDM_ROUTER_LAYERS=1`; off by default): generated flat
    /// patterns are put on `OUTLINE` / `THROUGH` / `DEPTH_<mm>`
    /// (`pdm_nesting::cnc_layers`), nests keep each contour's own layer through
    /// to the sheet DXF, and a part with blind features is never mirrored.
    pub router_layers: bool,
    /// Registry name of this worker (`PDM_WORKER_NAME`; default: the `HOSTNAME`
    /// environment variable, else the kernel's hostname, else `worker`). Stored
    /// in `jobs.locked_by` when a job is claimed and in the `workers` table, so
    /// the System panel shows which worker holds what.
    pub name: String,
    /// The job kinds this worker claims (`PDM_WORKER_KINDS`, comma-separated).
    /// `None` claims every server job kind — what a worker without the
    /// variable does. A worker on another server or container lists the kinds
    /// it should take (the heavy ones, e.g.); the local worker lists the rest,
    /// which is how a tool's work is offloaded away from the server box.
    pub kinds: Option<Vec<String>>,
    /// How many more times a nest solves the same parts when the solver's layout is refused
    /// (`PDM_NEST_EXTRA_TRIES`, default 2, at most 10). See `pdm_nesting::NestConfig::extra_tries`.
    pub nest_extra_tries: u32,
}

impl WorkerConfig {
    pub fn from_env() -> Self {
        let parse = |name: &str, def: u64| -> u64 {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(def)
        };
        Self {
            poll_interval: Duration::from_millis(parse("PDM_WORKER_POLL_MS", 1000)),
            batch_size: parse("PDM_WORKER_BATCH", 5) as i64,
            concurrency: parse("PDM_WORKER_CONCURRENCY", 2) as usize,
            cpu_cores: 0,
            solve_cli: std::env::var("PDM_SOLVECRAFT_CLI")
                .ok()
                .filter(|s| !s.is_empty()),
            dutchman_cli: std::env::var("PDM_DUTCHMAN_CLI")
                .ok()
                .filter(|s| !s.is_empty()),
            dutchman_timeout: Duration::from_secs(parse("PDM_DUTCHMAN_TIMEOUT_SECS", 1800)),
            drawing_pdf_timeout: Duration::from_secs(parse("PDM_DRAWING_PDF_TIMEOUT_SECS", 300)),
            sparrow_cli: std::env::var("PDM_SPARROW_CLI")
                .ok()
                .filter(|s| !s.is_empty()),
            router_layers: pdm_core::env_flag_set(
                std::env::var("PDM_ROUTER_LAYERS").ok().as_deref(),
            ),
            name: std::env::var("PDM_WORKER_NAME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(default_hostname)
                .unwrap_or_else(|| "worker".to_string()),
            kinds: std::env::var("PDM_WORKER_KINDS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|k| k.trim().to_string())
                        .filter(|k| !k.is_empty())
                        .collect::<Vec<String>>()
                })
                .filter(|k| !k.is_empty()),
            nest_extra_tries: parse("PDM_NEST_EXTRA_TRIES", 2).min(10) as u32,
        }
    }
}

pub struct Worker {
    pool: PgPool,
    store: Arc<BlobStore>,
    cfg: WorkerConfig,
}

impl Worker {
    pub fn new(pool: PgPool, store: Arc<BlobStore>, cfg: WorkerConfig) -> Self {
        Self { pool, store, cfg }
    }

    /// Run the worker loop until the task is cancelled (process shutdown).
    ///
    /// Each poll reads the host's task limit and claims queued jobs — only the
    /// kinds this worker lists, when `PDM_WORKER_KINDS` restricts it. The
    /// limit is this worker's own: every worker runs up to it at once, so a
    /// remote worker adds capacity. Jobs stay `queued` until a slot is free,
    /// then run immediately — a claimed job is not left sitting in `running`
    /// while it waits for a permit. The registry beat goes on a slower timer,
    /// and each poll puts back the jobs of workers that stopped beating.
    pub async fn run_forever(&self) {
        info!(
            poll_ms = self.cfg.poll_interval.as_millis() as u64,
            batch = self.cfg.batch_size,
            concurrency = self.cfg.concurrency,
            cli = ?self.cfg.solve_cli,
            name = %self.cfg.name,
            kinds = ?self.cfg.kinds,
            "worker started"
        );
        if let Some(kinds) = &self.cfg.kinds {
            for kind in kinds {
                if API_RUN_KINDS.contains(&kind.as_str()) {
                    warn!(
                        kind = %kind,
                        "PDM_WORKER_KINDS names a kind the API process runs; no worker claims it"
                    );
                } else if !CLAIMABLE_KINDS.contains(&kind.as_str()) {
                    warn!(
                        kind = %kind,
                        "PDM_WORKER_KINDS names an unknown kind; check the spelling (claimable kinds: {})",
                        CLAIMABLE_KINDS.join(", ")
                    );
                }
            }
        }
        let build = std::env::var("PDM_BUILD_TAG").unwrap_or_default();
        let host = default_hostname().unwrap_or_default();
        let mut last_beat: Option<std::time::Instant> = None;
        loop {
            // Heartbeat: register (or refresh) this worker so the System panel
            // shows it. A beat goes on its own timer, not on every poll; a
            // failed beat is retried on the next poll.
            if last_beat.map(|t| t.elapsed() >= HEARTBEAT_EVERY).unwrap_or(true) {
                match pdm_db::upsert_worker(
                    &self.pool,
                    &self.cfg.name,
                    self.cfg.kinds.as_deref().unwrap_or(&[]),
                    &build,
                    &host,
                )
                .await
                {
                    Ok(()) => last_beat = Some(std::time::Instant::now()),
                    Err(e) => warn!(error = %e, "worker heartbeat not written"),
                }
            }
            let limits = match pdm_db::get_worker_limits(&self.pool).await {
                Ok(l) => l,
                Err(e) => {
                    warn!(error = %e, "worker limits not read; using the env default");
                    pdm_db::WorkerLimits {
                        max_tasks: None,
                        cpu_cores: None,
                    }
                }
            };
            let max_tasks = i64::from(
                limits
                    .max_tasks
                    .unwrap_or(self.cfg.concurrency.max(1) as i32)
                    .clamp(1, 64),
            );
            let cpu_cores = u32::try_from(limits.cpu_cores.unwrap_or(0).clamp(0, 256)).unwrap_or(0);
            let mut cfg = self.cfg.clone();
            cfg.concurrency = usize::try_from(max_tasks).unwrap_or(1);
            cfg.cpu_cores = cpu_cores;
            // Agent jobs whose lease ran out go back to the queue or fail. Record each change.
            match pdm_db::settle_expired_agent_leases(&self.pool, None).await {
                Ok(settled) => {
                    for job in &settled {
                        pdm_db::record_settle_event(&self.pool, job, None, "lease_expired").await;
                    }
                }
                Err(e) => warn!(error = %e, "agent job leases not settled"),
            }
            // Server jobs of a worker that stopped beating (a remote worker
            // that died, say) go back to the queue or fail instead of holding
            // slots forever. Record each change.
            match pdm_db::settle_stale_worker_jobs(&self.pool).await {
                Ok(settled) => {
                    for job in &settled {
                        pdm_db::record_settle_event(&self.pool, job, None, "worker_stopped").await;
                    }
                }
                Err(e) => warn!(error = %e, "stale worker jobs not settled"),
            }
            let claimed = match pdm_db::claim_jobs(
                &self.pool,
                &self.cfg.name,
                self.cfg.kinds.as_deref(),
                cfg.batch_size,
                max_tasks,
            )
            .await
            {
                Ok(j) => j,
                Err(e) => {
                    warn!(error = %e, "claim_jobs failed; retrying next tick");
                    vec![]
                }
            };
            for job in claimed {
                let pool = self.pool.clone();
                let store = self.store.clone();
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    run_job(&pool, &store, &cfg, &job).await;
                });
            }
            tokio::time::sleep(self.cfg.poll_interval).await;
        }
    }
}

/// Environment variables that tell a child process how many cores it may use.
const CPU_LIMIT_VARS: &[&str] = &[
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "RAYON_NUM_THREADS",
    "NUMEXPR_NUM_THREADS",
    "GOMAXPROCS",
    "PDM_TASK_CPU_CORES",
];

fn apply_cpu_limit(cmd: &mut tokio::process::Command, cores: u32) {
    if cores == 0 {
        return;
    }
    let n = cores.to_string();
    for key in CPU_LIMIT_VARS {
        cmd.env(*key, &n);
    }
}

fn apply_cpu_limit_std(cmd: &mut std::process::Command, cores: u32) {
    if cores == 0 {
        return;
    }
    let n = cores.to_string();
    for key in CPU_LIMIT_VARS {
        cmd.env(*key, &n);
    }
}

pub(crate) fn limited_command(program: &str, cores: u32) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    apply_cpu_limit(&mut cmd, cores);
    cmd
}

/// A running job's end request. The API sets `jobs.cancel_requested`; a
/// watchdog task polls the row and feeds this, so a job that was ended stops
/// at its next process run (the child is killed) instead of running on.
pub(crate) struct Cancel {
    rx: watch::Receiver<bool>,
    /// The same flag, for the blocking nest solver, which cannot await the
    /// channel.
    flag: Arc<AtomicBool>,
}

impl Cancel {
    /// Watchdog: poll the job row for `cancel_requested` until it is set. Stops
    /// when the job leaves `running` (the worker settled it first) or the row
    /// is gone; transient poll errors are retried.
    fn start_watchdog(
        pool: &PgPool,
        job_id: Uuid,
        tx: watch::Sender<bool>,
        flag: &Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let pool = pool.clone();
        let flag = flag.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                match sqlx::query_scalar::<_, bool>(
                    "SELECT cancel_requested FROM jobs WHERE id = $1 AND status = 'running'",
                )
                .bind(job_id)
                .fetch_optional(&pool)
                .await
                {
                    Ok(Some(true)) => {
                        flag.store(true, Ordering::Relaxed);
                        let _ = tx.send(true);
                        break;
                    }
                    Ok(Some(false)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        debug!(job = %job_id, error = %e, "cancel poll failed; retrying");
                    }
                }
            }
        })
    }

    /// True once an end request was made for this job.
    fn is_set(&self) -> bool {
        self.flag.load(Ordering::Relaxed) || *self.rx.borrow()
    }

    /// Resolves once an end request is in (or the watchdog went away).
    async fn wait(&mut self) {
        loop {
            if *self.rx.borrow() {
                return;
            }
            if self.rx.changed().await.is_err() {
                // The watchdog went away: the value it last sent may still be
                // true, so check once more.
                if *self.rx.borrow() {
                    return;
                }
                return;
            }
        }
    }
}

/// The outcome of a cancellable process run: the child's output, or the
/// wall-clock budget elapsed (the child was killed). `Err(PdmError::Cancelled)`
/// when the job was ended (the child was killed too).
#[derive(Debug)]
pub(crate) enum ProcessRun {
    Output(std::process::Output),
    TimedOut,
}

/// Which side of the race in [`run_process`] won.
enum Winner {
    /// The child exited; its output (an IO error means it could not be read).
    Output(std::io::Result<std::process::Output>),
    /// The wall-clock budget elapsed; the child still runs and is killed next.
    TimedOut,
    /// The job was ended; the child still runs and is killed next.
    Cancelled,
}

/// Spawn the command and await it, racing its exit against the job's end
/// request and, when given, a wall-clock budget. Every task process goes
/// through here so an ended job releases its CPU at the next process boundary.
/// The command must keep `kill_on_drop(true)`: when the race ends on the
/// budget or end side, the wait future drops its child and the kill follows.
/// The child gets the same pipes as `Command::output()`: no stdin, and stdout
/// and stderr captured. `spawn()` alone lets the child write into the server's
/// own stdout and stderr, and the output that a job reads is then empty.
pub(crate) async fn run_process(
    cmd: &mut tokio::process::Command,
    budget: Option<Duration>,
    cancel: &mut Cancel,
) -> Result<ProcessRun, PdmError> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd
        .spawn()
        .map_err(|e| PdmError::Internal(format!("starting the task process: {e}")))?;
    let winner = if let Some(budget) = budget {
        tokio::select! {
            r = child.wait_with_output() => Winner::Output(r),
            _ = tokio::time::sleep(budget) => Winner::TimedOut,
            _ = cancel.wait() => Winner::Cancelled,
        }
    } else {
        tokio::select! {
            r = child.wait_with_output() => Winner::Output(r),
            _ = cancel.wait() => Winner::Cancelled,
        }
    };
    match winner {
        Winner::Output(r) => {
            Ok(ProcessRun::Output(r.map_err(|e| {
                PdmError::Internal(format!("running the task process: {e}"))
            })?))
        }
        Winner::TimedOut => Ok(ProcessRun::TimedOut),
        Winner::Cancelled => Err(PdmError::Cancelled),
    }
}

/// What a successfully executed job wants persisted on the version.
#[derive(Debug)]
enum Outcome {
    /// `design.analyze` produced measurements JSON.
    Measurements(serde_json::Value),
    /// `preview.render` produced a stored thumbnail blob.
    Thumbnail { sha256: String, size_bytes: i64 },
    /// `preview.model` produced a stored 3D model blob (OBJ mesh).
    Model {
        sha256: String,
        size_bytes: i64,
        format: String,
    },
    /// `cad.convert` produced a stored converted-STEP blob.
    DerivedStep { sha256: String, size_bytes: i64 },
    /// Nothing to persist (skip or unknown kind).
    Done,
}

async fn run_job_kind(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<Outcome, PdmError> {
    if cancel.is_set() {
        return Err(PdmError::Cancelled);
    }
    match job.kind.as_str() {
        "design.analyze" => Ok(Outcome::Measurements(
            analyze_design(pool, store, cfg, job, cancel).await?,
        )),
        "preview.render" => match render_preview(pool, store, cfg, job, cancel).await? {
            Some((sha256, size_bytes)) => Ok(Outcome::Thumbnail { sha256, size_bytes }),
            None => Ok(Outcome::Done),
        },
        "preview.model" => match export_model(pool, store, cfg, job, cancel).await? {
            Some((sha256, size_bytes, format)) => {
                Ok(Outcome::Model { sha256, size_bytes, format })
            }
            None => Ok(Outcome::Done),
        },
        "cad.convert" => match convert_cad(pool, store, cfg, job, cancel).await? {
            Some((sha256, size_bytes)) => Ok(Outcome::DerivedStep { sha256, size_bytes }),
            None => Ok(Outcome::Done),
        },
        "cad.solidcraft" => {
            convert_to_solidcraft(pool, store, cfg, job, cancel).await?;
            Ok(Outcome::Done)
        }
        "sheet.flat-pattern" => {
            generate_flat_pattern(pool, store, cfg, job, cancel).await?;
            Ok(Outcome::Done)
        }
        "onshape.import" => {
            onshape_import(pool, store, cfg, job, cancel).await?;
            Ok(Outcome::Done)
        }
        "laser.nest" => {
            run_laser_nest(pool, store, cfg, job, cancel).await?;
            Ok(Outcome::Done)
        }
        "drawing.pdf" => {
            drawing_pdf::make_release_drawings(pool, store, cfg, job, cancel).await?;
            Ok(Outcome::Done)
        }
        other => {
            debug!(kind = other, "unknown job kind; marking done");
            Ok(Outcome::Done)
        }
    }
}

/// Record a job's start or end in the audit log, so open pages update as it happens (live
/// updates). Kept out of the activity feeds; best effort: the job's own status is what counts.
async fn record_job_event(pool: &PgPool, job: &Job, action: &str, extra: serde_json::Value) {
    let mut detail = serde_json::json!({ "kind": job.kind });
    for key in ["item_id", "version_id", "nest_id"] {
        if let Some(v) = job.payload.get(key).filter(|v| v.is_string()) {
            detail[key] = v.clone();
        }
    }
    if let (Some(d), serde_json::Value::Object(extra)) = (detail.as_object_mut(), extra) {
        d.extend(extra);
    }
    if let Err(e) = pdm_db::record_audit(
        pool,
        job.org_id,
        None,
        "",
        action,
        "job",
        Some(job.id),
        Some(detail),
    )
    .await
    {
        warn!(job = %job.id, error = %e, "job event not recorded");
    }
}

fn job_stage(kind: &str) -> (&'static str, i16) {
    match kind {
        "laser.nest" => ("Preparing nest", 10),
        "design.analyze" => ("Measuring", 10),
        "preview.render" => ("Rendering", 10),
        "preview.model" => ("Exporting model", 10),
        "cad.convert" => ("Converting", 10),
        "cad.solidcraft" => ("Converting to SolidCraft", 10),
        "sheet.flat-pattern" => ("Flattening", 10),
        "onshape.import" => ("Importing from Onshape", 10),
        "drawing.pdf" => ("Making drawing PDFs", 10),
        _ => ("Running", 10),
    }
}

async fn run_job(pool: &PgPool, store: &Arc<BlobStore>, cfg: &WorkerConfig, job: &Job) {
    record_job_event(pool, job, "job.started", serde_json::json!({})).await;
    let (note, pct) = job_stage(&job.kind);
    let _ = pdm_db::set_job_progress(pool, job.id, pct, note).await;
    // The watchdog polls for an end request on this job while it runs; the
    // process runs race against it and kill their child when it arrives.
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let watchdog = Cancel::start_watchdog(pool, job.id, cancel_tx, &cancel_flag);
    let mut cancel = Cancel {
        rx: cancel_rx,
        flag: cancel_flag,
    };
    let outcome = run_job_kind(pool, store, cfg, job, &mut cancel).await;
    watchdog.abort();
    let ended = matches!(&outcome, Err(PdmError::Cancelled));
    let result: Result<(), PdmError> = match outcome {
        Ok(Outcome::Measurements(m)) => persist_measurements(pool, job, m).await,
        Ok(Outcome::Thumbnail { sha256, size_bytes }) => {
            persist_thumbnail(pool, job, &sha256, size_bytes).await
        }
        Ok(Outcome::Model { sha256, size_bytes, format }) => {
            persist_model(pool, job, &sha256, size_bytes, &format).await
        }
        Ok(Outcome::DerivedStep { sha256, size_bytes }) => {
            store_derived_step(pool, job, &sha256, size_bytes).await
        }
        Ok(Outcome::Done) => Ok(()),
        Err(e) => Err(e),
    };
    if ended {
        settle_cancelled(pool, job).await;
        return;
    }
    let (ok, err) = match result {
        Ok(()) => (true, String::new()),
        Err(e) => (false, e.to_string()),
    };
    if !ok
        && job.kind == "cad.solidcraft"
        && let Some(version_id) = version_id_from_job(job)
    {
        let _ = sqlx::query("UPDATE file_versions SET derived_solidcraft_error = $3 WHERE id = $1 AND derived_solidcraft_job_id = $2")
            .bind(version_id).bind(job.id).bind(&err).execute(pool).await;
    }

    let _ = pdm_db::record_job_attempt(pool, job.id, ok, &err).await;
    if ok {
        let _ = pdm_db::complete_job(pool, job.id, true, "").await;
    } else if job.attempts + 1 < job.max_attempts {
        let _ = sqlx::query(
            "UPDATE jobs SET status = 'queued', last_error = $2, run_after = now() + interval '30 seconds',
                    progress = NULL, progress_note = '', updated_at = now() WHERE id = $1",
        )
        .bind(job.id)
        .bind(&err)
        .execute(pool)
        .await;
        warn!(job = %job.id, error = %err, "job will be retried");
    } else {
        let _ = pdm_db::complete_job(pool, job.id, false, &err).await;
        let _ = sqlx::query("UPDATE jobs SET status = 'dead' WHERE id = $1")
            .bind(job.id)
            .execute(pool)
            .await;
        warn!(job = %job.id, error = %err, "job dead-lettered");
        // A terminally failed laser.nest job leaves the nest "running" otherwise.
        if job.kind == "laser.nest"
            && let Some(nest_id) = nest_id_from_job(job)
        {
            let _ = pdm_db::set_laser_nest_status(pool, job.org_id, nest_id, "failed", Some(&err))
                .await;
        }
    }
    // Last, so a page that refetches on this event sees the job's new status.
    if ok {
        record_job_event(pool, job, "job.finished", serde_json::json!({})).await;
    } else {
        let retrying = job.attempts + 1 < job.max_attempts;
        let error: String = err.chars().take(300).collect();
        record_job_event(
            pool,
            job,
            "job.failed",
            serde_json::json!({ "error": error, "retrying": retrying }),
        )
        .await;
    }
}

/// Settle a job the org ended: mark it `cancelled`, clear what a cancelled
/// SolidCraft conversion recorded, settle an ended nest, and record the event
/// last, so a page that refetches on it sees the new status.
async fn settle_cancelled(pool: &PgPool, job: &Job) {
    let settled = match pdm_db::finalize_cancelled_job(pool, job.id).await {
        Ok(settled) => settled,
        Err(e) => {
            warn!(job = %job.id, error = %e, "settling the ended job failed");
            return;
        }
    };
    if !settled {
        // The job left `running` between the end request and the kill: its real
        // outcome stands, and its normal event already fired.
        warn!(job = %job.id, "end request settled after the job finished");
        return;
    }
    if job.kind == "cad.solidcraft"
        && let Some(version_id) = version_id_from_job(job)
    {
        let _ = sqlx::query("UPDATE file_versions SET derived_solidcraft_error = '' WHERE id = $1 AND derived_solidcraft_job_id = $2")
            .bind(version_id).bind(job.id).execute(pool).await;
    }
    // An ended nest settles to `cancelled`, not `failed`.
    if job.kind == "laser.nest"
        && let Some(nest_id) = nest_id_from_job(job)
    {
        let _ = pdm_db::set_laser_nest_status(pool, job.org_id, nest_id, "cancelled", None).await;
    }
    info!(job = %job.id, kind = %job.kind, "job ended");
    record_job_event(pool, job, "job.cancelled", serde_json::json!({})).await;
}

fn version_id_from_job(job: &Job) -> Option<Uuid> {
    job.payload
        .get("version_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

fn nest_id_from_job(job: &Job) -> Option<Uuid> {
    job.payload
        .get("nest_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// Persist analysis results; when the design's timeline contains sheet-metal
/// features, flag the item as a sheet-metal part (unless a spec exists).
async fn persist_measurements(
    pool: &PgPool,
    job: &Job,
    measurements: serde_json::Value,
) -> Result<(), PdmError> {
    if let (Some(item_id), true) = (
        item_id_from_job(job),
        pdm_core::measurements_have_sheet_metal_features(&measurements),
    ) {
        let flagged = pdm_db::auto_flag_sheet_metal(pool, job.org_id, item_id).await?;
        if flagged {
            info!(item = %item_id, "sheet-metal features in design timeline; item flagged as sheet metal");
        }
        // Generate the flat pattern for this version too; a failed generation
        // is retried by the job's normal attempts and can be re-requested from
        // the item's Sheet metal tab.
        if let Some(version_id) = version_id_from_job(job) {
            let _ = pdm_db::enqueue_job(
                pool,
                job.org_id,
                "sheet.flat-pattern",
                &serde_json::json!({
                    "version_id": version_id,
                    "item_id": item_id,
                    "filename": job.payload.get("filename").and_then(|v| v.as_str()).unwrap_or_default(),
                }),
            )
            .await;
        }
    }
    store_measurements(pool, job, measurements).await
}

async fn store_measurements(
    pool: &PgPool,
    job: &Job,
    measurements: serde_json::Value,
) -> Result<(), PdmError> {
    let Some(version_id) = version_id_from_job(job) else {
        return Err(PdmError::Validation("job has no version_id".into()));
    };
    sqlx::query("UPDATE file_versions SET measurements = $2 WHERE id = $1")
        .bind(version_id)
        .bind(&measurements)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

async fn persist_thumbnail(
    pool: &PgPool,
    job: &Job,
    sha256: &str,
    size_bytes: i64,
) -> Result<(), PdmError> {
    let Some(version_id) = version_id_from_job(job) else {
        return Err(PdmError::Validation("job has no version_id".into()));
    };
    pdm_db::store_thumbnail(pool, version_id, sha256, size_bytes).await
}

async fn persist_model(
    pool: &PgPool,
    job: &Job,
    sha256: &str,
    size_bytes: i64,
    format: &str,
) -> Result<(), PdmError> {
    let Some(version_id) = version_id_from_job(job) else {
        return Err(PdmError::Validation("job has no version_id".into()));
    };
    pdm_db::store_model(pool, version_id, sha256, size_bytes, format).await
}

async fn store_derived_step(
    pool: &PgPool,
    job: &Job,
    sha256: &str,
    size_bytes: i64,
) -> Result<(), PdmError> {
    let Some(version_id) = version_id_from_job(job) else {
        return Err(PdmError::Validation("job has no version_id".into()));
    };
    pdm_db::store_derived_step(pool, version_id, sha256, size_bytes).await?;
    // Record the converted STEP in the item's output registry (issue #86).
    // Best effort, like the other derived records: the version's own pointer
    // is what the portal reads, the registry is the provenance view.
    let item_id = match item_id_from_job(job) {
        Some(id) => Some(id),
        None => pdm_db::version_source(pool, job.org_id, version_id)
            .await
            .ok()
            .flatten()
            .map(|s| s.item_id),
    };
    if let Some(item_id) = item_id {
        let _ = pdm_db::create_item_output(
            pool,
            job.org_id,
            item_id,
            pdm_core::ItemOutput::KIND_STEP,
            sha256,
            size_bytes,
            version_id,
            "generated",
            "solidcraft-cli convert",
            &serde_json::json!({}),
        )
        .await;
    }
    Ok(())
}

fn item_id_from_job(job: &Job) -> Option<Uuid> {
    job.payload
        .get("item_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// How the committed file's name reads to the CLI: its extension (lower case,
/// empty when the job predates filenames), and the file record itself.
struct CommittedFile {
    filename: String,
    ext: String,
}

/// Whether the SolidCraft CAD CLI may run jobs on this server: the tool must
/// be turned on in Settings › System (a host admin's Install switch). Off,
/// the CLI jobs skip with a message, as they do when the CLI is not
/// configured. A database hiccup reads as on: the configured-CLI check still
/// applies, and one unreadable setting must not stop the jobs.
pub(crate) async fn cad_cli_tool_enabled(pool: &PgPool) -> bool {
    match pdm_db::host_tool_setting(pool, pdm_db::ToolKey::CadCli).await {
        Ok(setting) => setting.enabled,
        Err(e) => {
            debug!(%e, "could not read the CAD CLI settings; running as if it is on");
            true
        }
    }
}

async fn committed_file(pool: &PgPool, job: &Job) -> Result<CommittedFile, PdmError> {
    let Some(item_id) = item_id_from_job(job) else {
        // Jobs enqueued before item ids were recorded: the blob was written
        // `.solvecraft` and opened as such.
        return Ok(CommittedFile {
            filename: String::new(),
            ext: String::new(),
        });
    };
    let filename = if let Some(filename) = job.payload.get("filename").and_then(|v| v.as_str()) {
        filename.to_string()
    } else {
        pdm_db::get_file(pool, item_id)
            .await?
            .map(|f| f.filename)
            .unwrap_or_default()
    };
    let ext = std::path::Path::new(&filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    Ok(CommittedFile { filename, ext })
}

/// Run `solvecraft-cli eval` on the committed blob; return measurements JSON.
async fn analyze_design(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<serde_json::Value, PdmError> {
    let version_id = job
        .payload
        .get("version_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| PdmError::Validation("missing version_id in job payload".into()))?;

    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("version {version_id}")))?;
    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("blob for version".into()))?;

    let Some(cli) = cfg.solve_cli.as_deref() else {
        return Ok(
            serde_json::json!({ "skipped": true, "reason": "solvecraft-cli not configured" }),
        );
    };
    if !cad_cli_tool_enabled(pool).await {
        return Ok(serde_json::json!({
            "skipped": true,
            "reason": "SolidCraft CLI is turned off in Settings › System"
        }));
    }

    // Measurements come from the CLI opening the file: only formats it opens
    // directly (not the convert-then-read B-rep set, not documents at all).
    let file = committed_file(pool, job).await?;
    let plan = if file.ext.is_empty() {
        pdm_core::PreviewPlan::Direct
    } else {
        pdm_core::preview_plan(&file.filename)
    };
    if plan != pdm_core::PreviewPlan::Direct {
        let reason = if plan == pdm_core::PreviewPlan::Convert {
            format!(
                "measurements are not extracted from .{} files yet (the preview restates them as STEP instead)",
                file.ext
            )
        } else {
            "measurements are rendered for CAD files the CLI opens: designs, STEP/IGES, FreeCAD, Rhino, Inventor and meshes".into()
        };
        debug!(version = %version_id, "design.analyze skipped");
        return Ok(serde_json::json!({ "skipped": true, "reason": reason }));
    }

    let data = store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    // The real extension: a `.step` written `.solvecraft` would be misread as a design.
    let ext = if file.ext.is_empty() {
        "solvecraft"
    } else {
        file.ext.as_str()
    };
    let tmp = std::env::temp_dir().join(format!("pdm-job-{}.{ext}", job.id));
    std::fs::write(&tmp, &data).map_err(|e| PdmError::Storage(e.to_string()))?;

    let mut eval = limited_command(cli, cfg.cpu_cores);
    eval.arg("eval").arg(&tmp).kill_on_drop(true);
    let out = match run_process(&mut eval, None, cancel).await? {
        ProcessRun::Output(out) => out,
        ProcessRun::TimedOut => {
            return Err(PdmError::Internal("solvecraft-cli eval timed out".into()));
        }
    };
    let _ = std::fs::remove_file(&tmp);

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        return Err(PdmError::Internal(format!(
            "solvecraft-cli eval failed: {stderr}"
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(&stdout).map_err(|e| PdmError::Internal(format!("bad eval output: {e}")))
}

/// Whether router layers apply to one job: on when the process sets
/// `PDM_ROUTER_LAYERS`, or when the job's org turned them on in its nest
/// defaults. The parsing and the combination live in [`pdm_core`] so the API's
/// staleness check reads the setting exactly the way generation does.
fn router_layers_on(env: bool, org: Option<&pdm_core::NestDefaults>) -> bool {
    pdm_core::router_layers_enabled(env, org)
}

/// A JSON array of three numbers as `[x, y, z]`.
fn point3(v: &serde_json::Value) -> Option<[f64; 3]> {
    let a = v.as_array()?;
    if a.len() != 3 {
        return None;
    }
    Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?])
}

/// Run the probe without saving changes. `run --results` prints command results;
/// `eval` prints a design measurement even for a face query. On failure the error text is the CLI's own
/// (its stderr, else stdout) so the caller can branch on what the probe said.
async fn cli_results(
    cli: &str,
    design: &std::path::Path,
    script: &serde_json::Value,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<serde_json::Value, String> {
    let work = tempfile::Builder::new()
        .prefix("pdm-probe-")
        .tempdir()
        .map_err(|e| format!("temp dir: {e}"))?;
    let script_path = work.path().join("script.json");
    tokio::fs::write(&script_path, script.to_string())
        .await
        .map_err(|e| e.to_string())?;
    let mut run = limited_command(cli, cpu_cores);
    run.arg("run")
        .arg(&script_path)
        .arg("--in")
        .arg(design)
        .arg("--results")
        .kill_on_drop(true);
    let out = match run_process(&mut run, None, cancel).await {
        Ok(ProcessRun::Output(out)) => out,
        Ok(ProcessRun::TimedOut) => return Err("solidcraft-cli probe timed out".into()),
        Err(e) => return Err(e.to_string()),
    };
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        return Err(if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        });
    }
    serde_json::from_str(&stdout).map_err(|e| format!("bad eval output: {e}"))
}

/// What `sheet_recognize_params` decides about a design that needs (or does
/// not need) `sheet.recognize` before `sheet.export_dxf`.
enum RecognizeDecision {
    /// The design already has a sheet-metal body: export as-is. The thickness
    /// is whatever `sheet.measure_body` reported, when it reported one.
    AlreadySheetMetal { thickness_mm: Option<f64> },
    /// Recognize the single body as sheet metal, machining from the face at
    /// `face_point`. `thickness_mm` is the body's thickness from
    /// `sheet.measure_body`, or the chosen pair of sheet faces' separation.
    Recognize {
        body: String,
        face_point: [f64; 3],
        thickness_mm: Option<f64>,
    },
}

/// The `sheet.recognize` parameters a design needs before `sheet.export_dxf`.
///
/// A design restated from a neutral format has geometry but no sheet metal:
/// its single body is recognized as sheet metal — the sheet's thickness comes
/// from the geometry, the pockets and cut-outs from the model. The face is a
/// point on one of the body's two large parallel sheet faces, chosen by
/// [`select_up_face`]: the face the pockets open from, or a positive-axis
/// sheet face when the part has no pockets. `model.faces` reports a point
/// that lies on the face itself (a bounding-box centre can fall inside a
/// pocket opening, and the CLI refuses a point that is not on a face). A
/// design that is not one flat body, or whose pockets open from both sheet
/// faces, is refused with what to fix.
async fn sheet_recognize_params(
    cli: &str,
    design: &std::path::Path,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<RecognizeDecision, String> {
    let probe =
        serde_json::json!({"commands": [{"command": "sheet.flat_pattern", "params": {}}]});
    match cli_results(cli, design, &probe, cpu_cores, cancel).await {
        Ok(_) => {
            // Already sheet metal: only the thickness is worth asking for, and
            // only so the flat pattern's generation can record it. Naming the
            // body needs a measurement first; a refusal there just leaves the
            // thickness unknown.
            let thickness_mm = match body_name_from_measure(cli, design, cpu_cores, cancel).await {
                Some(body) => measure_body_thickness(cli, design, &body, cpu_cores, cancel).await,
                None => None,
            };
            return Ok(RecognizeDecision::AlreadySheetMetal { thickness_mm });
        }
        Err(text) if text.contains("no sheet metal body") => {}
        Err(text) => return Err(format!("sheet metal probe failed: {text}")),
    }
    let measure = serde_json::json!({
        "commands": [{"command": "inspect.measure", "params": {"summary": true}}]
    });
    let measured = cli_results(cli, design, &measure, cpu_cores, cancel)
        .await
        .map_err(|e| format!("measuring the design failed: {e}"))?;
    let bodies = measured
        .get(0)
        .and_then(|result| result.get("bodies"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if bodies.len() != 1 {
        return Err(format!(
            "a router flat pattern needs a single-body part; this design has {} bodies — \
             send the part alone",
            bodies.len()
        ));
    }
    let Some(body) = bodies[0].get("name").and_then(|v| v.as_str()) else {
        return Err("the design's body has no name".into());
    };
    let thickness_mm = measure_body_thickness(cli, design, body, cpu_cores, cancel).await;
    let faces = serde_json::json!({
        "commands": [{"command": "model.faces", "params": {"body": body}}]
    });
    let face_report = cli_results(cli, design, &faces, cpu_cores, cancel)
        .await
        .map_err(|e| format!("reading the design's faces failed: {e}"))?;
    let mut faces_info = Vec::new();
    for group in face_report.as_array().into_iter().flatten() {
        for face in group
            .get("faces")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if face.get("surface_type").and_then(|v| v.as_str()) != Some("plane") {
                continue;
            }
            let (Some(normal), Some(point)) =
                (face.get("plane_normal").and_then(point3), face.get("point").and_then(point3))
            else {
                continue;
            };
            let area = face.get("area").and_then(|v| v.as_f64()).unwrap_or(0.0);
            faces_info.push(FaceInfo { normal, point, area });
        }
    }
    match select_up_face(&faces_info, thickness_mm) {
        Ok(UpFaceChoice::Face(point, thickness)) => Ok(RecognizeDecision::Recognize {
            body: body.to_string(),
            face_point: point,
            thickness_mm: thickness.or(thickness_mm),
        }),
        Ok(UpFaceChoice::BothSides) => Err(
            "pockets open from both sheet faces of this part: it needs two setups, so a single router flat pattern cannot be made — send the part as two single-sided parts".into(),
        ),
        Err(e) => Err(e),
    }
}

/// A face as `model.faces` lists it, reduced to what the up-face choice
/// needs: its outward normal, a point on it, and its area.
struct FaceInfo {
    normal: [f64; 3],
    point: [f64; 3],
    area: f64,
}

enum UpFaceChoice {
    /// A point on the face the router machines from, and the sheet faces'
    /// separation when a pair was found (the thickness).
    Face([f64; 3], Option<f64>),
    /// Pocket floors face both sheet faces.
    BothSides,
}

fn select_up_face(
    faces: &[FaceInfo],
    thickness_mm: Option<f64>,
) -> Result<UpFaceChoice, String> {
    let planar: Vec<&FaceInfo> = faces
        .iter()
        .filter(|f| f.normal.iter().all(|v| v.is_finite()) && f.point.iter().all(|v| v.is_finite()))
        .collect();
    if planar.is_empty() {
        return Err(
            "no flat face on this part: the router machines from a sheet face, so this design cannot be made into a router flat pattern".into(),
        );
    }
    // The sheet faces: the pair of parallel, opposite planar faces with the
    // largest combined area, thickness apart when the thickness is known.
    let pair = find_sheet_face_pair(&planar, thickness_mm).or_else(|| find_sheet_face_pair(&planar, None));
    let Some((f, g)) = pair else {
        if planar.len() == 1 {
            // A report naming one planar face only: it is the sheet face the
            // export was asked about.
            return Ok(UpFaceChoice::Face(planar[0].point, None));
        }
        return Err(
            "no pair of parallel sheet faces on this part: it is not a flat panel, so a router flat pattern cannot be made".into(),
        );
    };
    let (f_face, g_face) = (f, g);
    let n_f = unit(f_face.normal);
    // Pocket floors: planar faces parallel to the sheet faces, strictly
    // between their planes. A floor's normal points toward the face its
    // pocket opens from.
    let mut toward_f = false;
    let mut toward_g = false;
    for h in planar.iter().copied() {
        if std::ptr::eq(h, f_face) || std::ptr::eq(h, g_face) {
            continue;
        }
        let nh = unit(h.normal);
        if nh.dot(n_f).abs() <= 1.0 - 1e-6 {
            continue;
        }
        let d = nh.dot(n_f);
        if plane_between(h.point, n_f, f_face.point, g_face.point) {
            if d > 0.0 {
                toward_f = true;
            } else {
                toward_g = true;
            }
        }
    }
    if toward_f && toward_g {
        return Ok(UpFaceChoice::BothSides);
    }
    let separation = f_face.point.dot(n_f) - g_face.point.dot(n_f);
    let thickness = Some(separation.abs());
    if toward_f {
        return Ok(UpFaceChoice::Face(f_face.point, thickness));
    }
    if toward_g {
        return Ok(UpFaceChoice::Face(g_face.point, thickness));
    }
    // No pockets: take the sheet face pointing along a positive axis (+Z,
    // then +X, then +Y), so the same part gives the same DXF in any pose.
    let chosen = if n_f[2] > 0.5 || n_f[0] > 0.5 || n_f[1] > 0.5 {
        f_face
    } else {
        g_face
    };
    Ok(UpFaceChoice::Face(chosen.point, thickness))
}

fn find_sheet_face_pair<'a>(
    planar: &[&'a FaceInfo],
    thickness_mm: Option<f64>,
) -> Option<(&'a FaceInfo, &'a FaceInfo)> {
    let mut best: Option<(&FaceInfo, &FaceInfo, f64)> = None;
    for (i, f) in planar.iter().enumerate() {
        for (j, g) in planar.iter().enumerate() {
            if i == j {
                continue;
            }
            let nf = unit(f.normal);
            let ng = unit(g.normal);
            if nf.dot(ng) > -1.0 + 1e-6 {
                continue;
            }
            let separation = (f.point.dot(nf) - g.point.dot(nf)).abs();
            if let Some(t) = thickness_mm
                && (separation - t).abs() > 0.01
            {
                continue;
            }
            let area = f.area + g.area;
            if best.is_none_or(|(_, _, best_area)| area > best_area) {
                best = Some((f, g, area));
            }
        }
    }
    best.map(|(f, g, _)| (f, g))
}

trait Dot3 {
    fn dot(self, other: [f64; 3]) -> f64;
}

impl Dot3 for [f64; 3] {
    fn dot(self, other: [f64; 3]) -> f64 {
        self[0] * other[0] + self[1] * other[1] + self[2] * other[2]
    }
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let len = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    if len > 0.0 && v.iter().all(|x| x.is_finite()) {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        v
    }
}

fn plane_between(p: [f64; 3], n: [f64; 3], a: [f64; 3], b: [f64; 3]) -> bool {
    let d = p.dot(n);
    let lo = a.dot(n).min(b.dot(n));
    let hi = a.dot(n).max(b.dot(n));
    d > lo + 1e-3 && d < hi - 1e-3
}

async fn measure_body_thickness(
    cli: &str,
    design: &std::path::Path,
    body: &str,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Option<f64> {
    if body.is_empty() {
        return None;
    }
    let probe = serde_json::json!({
        "commands": [{"command": "sheet.measure_body", "params": {"body": body}}]
    });
    cli_results(cli, design, &probe, cpu_cores, cancel)
        .await
        .ok()
        .and_then(|r| {
            r.get(0)
                .and_then(|v| v.get("thickness_mm"))
                .and_then(serde_json::Value::as_f64)
                .filter(|t| t.is_finite() && *t > 0.0)
        })
}

async fn body_name_from_measure(
    cli: &str,
    design: &std::path::Path,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Option<String> {
    let measure = serde_json::json!({
        "commands": [{"command": "inspect.measure", "params": {"summary": true}}]
    });
    cli_results(cli, design, &measure, cpu_cores, cancel)
        .await
        .ok()
        .and_then(|r| {
            r.get(0)
                .and_then(|v| v.get("bodies"))
                .and_then(serde_json::Value::as_array)
                .filter(|bodies| bodies.len() == 1)
                .and_then(|bodies| bodies[0].get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
}

/// The `solidcraft-cli run` of a flat-pattern export. With `report`, the run also
/// writes SolidCraft's JSON report there (`--results --timings --json-out`).
/// Without it, the run is the old shape of the command.
fn export_run(
    cli: &str,
    cores: u32,
    script: &std::path::Path,
    design: &std::path::Path,
    report: Option<&std::path::Path>,
) -> tokio::process::Command {
    let mut run = limited_command(cli, cores);
    run.arg("run")
        .arg(script)
        .arg("--in")
        .arg(design)
        .kill_on_drop(true);
    if let Some(report) = report {
        run.arg("--results")
            .arg("--timings")
            .arg("--json-out")
            .arg(report);
    }
    run
}

/// True when an older solidcraft-cli refused one of the report options. solidcraft-cli 0.50.0 and
/// 0.77.0 both say `error: run doesn't take --<option> (...)` for an option they do not know. An
/// error that only names an option (a report that cannot be written) does not count, so that run
/// fails as before and is not run again without its report.
fn refuses_report_options(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    ["doesn't take --results", "doesn't take --timings", "doesn't take --json-out"]
        .iter()
        .any(|refusal| text.contains(refusal))
}

/// The rebuilt texts of one export run. A report that cannot be read counts as
/// one body line, so the warning fails closed. The DXF is still made.
fn rebuilt_of_report(
    report: Result<serde_json::Value, String>,
    sketches: &std::collections::BTreeSet<String>,
) -> pdm_solidcraft_rebuilt::Rebuilt {
    let unread = |why: &str| {
        pdm_solidcraft_rebuilt::Rebuilt::sort(
            vec![format!(
                "The server could not read SolidCraft's report of this run ({why}), so it cannot tell whether SolidCraft rebuilt the design with another shape"
            )],
            sketches,
        )
    };
    match report {
        Ok(value)
            if value
                .get(pdm_solidcraft_rebuilt::REBUILT_KEY)
                .is_some_and(|list| !list.is_array()) =>
        {
            unread("its rebuilt_differently value is not a list")
        }
        Ok(value) if value.is_object() => {
            pdm_solidcraft_rebuilt::Rebuilt::sort(pdm_solidcraft_rebuilt::listed(&value), sketches)
        }
        Ok(_) => unread("the report is not a JSON object"),
        Err(why) => unread(&why),
    }
}

/// The sketch names of a `.sc` design: the features of its `document.json`. A design that is
/// not a ZIP archive is read as the JSON of `document.json` itself, as the agent reads it. Empty
/// when neither reads.
fn design_sketch_names(design: &[u8]) -> std::collections::BTreeSet<String> {
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(design)) else {
        return pdm_solidcraft_rebuilt::sketch_names(design);
    };
    let Ok(mut entry) = archive.by_name("document.json") else {
        return std::collections::BTreeSet::new();
    };
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(&mut entry, &mut bytes).is_err() {
        return std::collections::BTreeSet::new();
    }
    pdm_solidcraft_rebuilt::sketch_names(&bytes)
}

/// `sheet.flat-pattern`: generate the flat-pattern DXF for a version's design
/// via `solidcraft-cli run <script> --in <design>` (`sheet.export_dxf`) and
/// store the result on the item's sheet-metal spec. The export run also writes
/// SolidCraft's JSON report. The output row records its `rebuilt_differently`
/// texts (all of them, and the ones about a body), so the Outputs tab and the
/// nests can show them. An old CLI that does not take the report options runs
/// as before.
async fn generate_flat_pattern(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let version_id = version_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing version_id".into()))?;
    let source = pdm_db::version_source(pool, job.org_id, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("source version".into()))?;
    let router_item = pdm_db::is_onshape_router_part(pool, job.org_id, source.item_id).await?;
    let onshape_router =
        router_item || job.payload.get("router").and_then(|v| v.as_bool()) == Some(true);
    // An explicit regeneration (the Outputs tab's Regenerate) must not end
    // "done" without producing anything: with the CLI missing or turned off,
    // fail the job with the reason instead of skipping it.
    let require_cli = job.payload.get("require_cli").and_then(|v| v.as_bool()) == Some(true);
    let Some(cli) = cfg.solve_cli.as_deref().filter(|cli| !cli.trim().is_empty()) else {
        if onshape_router || require_cli {
            return Err(PdmError::BadRequest("SolidCraft CLI is not configured".into()));
        }
        debug!(version = %version_id, "sheet.flat-pattern skipped: SolidCraft CLI not configured");
        return Ok(());
    };
    if !cad_cli_tool_enabled(pool).await {
        if onshape_router || require_cli {
            return Err(PdmError::BadRequest(
                "SolidCraft CLI is turned off in Settings › System".into(),
            ));
        }
        debug!(version = %version_id, "sheet.flat-pattern skipped: SolidCraft CLI is turned off");
        return Ok(());
    }
    let org_defaults = pdm_db::get_org_nest_defaults(pool, job.org_id).await?;
    let router_layers = onshape_router || router_layers_on(cfg.router_layers, org_defaults.as_ref());
    let file = committed_file(pool, job).await?;
    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("version".into()))?;
    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("source blob".into()))?;

    // Design source: a native SolidCraft design checked in directly (the version's own
    // format, not the item file's — a `.sc` may live on a `.ipt` item), otherwise this
    // version's converted `.sc` artifact (imported CAD and the like).
    let design_native =
        matches!(version.native_format.as_str(), "sc" | "solidcraft" | "solvecraft");
    // The design's exact blob sha: recorded with the output so a redone
    // conversion (same version, a new .sc artifact) marks the flat pattern stale.
    let (design_sha, design_data): (String, Vec<u8>) = if design_native {
        let data = store
            .get_by_sha(&blob.sha256)
            .await
            .map_err(|e| PdmError::Storage(e.to_string()))?;
        (blob.sha256.clone(), data)
    } else {
        let artifact = pdm_db::get_solidcraft_artifact(pool, version_id).await?;
        let sha = artifact.sha256.ok_or_else(|| {
            PdmError::Validation(format!(
                "flat-pattern generation needs a SolidCraft design: .{} has no converted \
                     .sc artifact — run Convert to SolidCraft first, or attach the DXF manually",
                file.ext
            ))
        })?;
        let data = store
            .get_by_sha(&sha)
            .await
            .map_err(|e| PdmError::Storage(e.to_string()))?;
        (sha, data)
    };

    let work = tempfile::Builder::new()
        .prefix("pdm-flat-")
        .tempdir()
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let design = work.path().join("design.sc");
    let script = work.path().join("export.json");
    let out = work.path().join("flat.dxf");
    tokio::fs::write(&design, &design_data)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    // A design restated from a neutral format (an Onshape STEP and the like)
    // has no sheet-metal body, and `sheet.export_dxf` refuses it. Probe for
    // one; when the design has none, recognize its single body as sheet metal
    // first — the sheet's thickness comes from the geometry, the pockets and
    // cut-outs from the model — so the export sees the flat pattern.
    let mut commands = Vec::new();
    let mut recognized_thickness = None;
    if onshape_router {
        match sheet_recognize_params(cli, &design, cfg.cpu_cores, cancel).await {
            Ok(RecognizeDecision::Recognize {
                body,
                face_point,
                thickness_mm,
            }) => {
                commands.push(serde_json::json!({
                    "command": "sheet.recognize",
                    "params": { "body": body, "face": face_point, "new_rule": "router-part" }
                }));
                recognized_thickness = thickness_mm;
            }
            Ok(RecognizeDecision::AlreadySheetMetal { thickness_mm }) => {
                recognized_thickness = thickness_mm;
            }
            Err(e) => {
                return Err(PdmError::Internal(format!(
                    "flat pattern: sheet metal probe failed: {e}"
                )));
            }
        }
    }
    let recognized = !commands.is_empty();
    commands.push(serde_json::json!({
        "command": "sheet.export_dxf",
        "params": { "path": out.to_str().unwrap_or_default() }
    }));
    let script_text = serde_json::json!({ "commands": commands }).to_string();
    tokio::fs::write(&script, script_text)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    let report = work.path().join("report.json");
    let mut run = export_run(cli, cfg.cpu_cores, &script, &design, Some(report.as_path()));
    let mut cmd = match run_process(&mut run, None, cancel).await? {
        ProcessRun::Output(cmd) => cmd,
        ProcessRun::TimedOut => {
            return Err(PdmError::Internal("solidcraft-cli run timed out".into()));
        }
    };
    // An older CLI does not know the report options. Run it again without
    // them: the DXF is made as before, with no report.
    let mut with_report = true;
    if !cmd.status.success() && refuses_report_options(&cmd.stderr) {
        with_report = false;
        let mut run = export_run(cli, cfg.cpu_cores, &script, &design, None);
        cmd = match run_process(&mut run, None, cancel).await? {
            ProcessRun::Output(cmd) => cmd,
            ProcessRun::TimedOut => {
                return Err(PdmError::Internal("solidcraft-cli run timed out".into()));
            }
        };
    }
    if !cmd.status.success() {
        let stderr = String::from_utf8_lossy(&cmd.stderr);
        return Err(PdmError::Internal(format!(
            "solidcraft-cli run ({}) failed: {}",
            if recognized {
                "sheet.recognize + sheet.export_dxf"
            } else {
                "sheet.export_dxf"
            },
            stderr.trim()
        )));
    }
    // What SolidCraft rebuilt differently, from its JSON report. The DXF is
    // made either way: the texts only warn a nest.
    let sketches = design_sketch_names(&design_data);
    let rebuilt = if with_report {
        let report_read = match tokio::fs::read(&report).await {
            Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|e| format!("the report is not JSON: {e}")),
            Err(e) => Err(format!("the report is not readable: {e}")),
        };
        rebuilt_of_report(report_read, &sketches)
    } else {
        pdm_solidcraft_rebuilt::Rebuilt::sort(Vec::new(), &std::collections::BTreeSet::new())
    };
    let dxf = tokio::fs::read(&out)
        .await
        .map_err(|e| PdmError::Storage(format!("flat pattern not written: {e}")))?;
    if dxf.is_empty() {
        return Err(PdmError::Internal("flat pattern DXF is empty".into()));
    }
    // Router layers from the model: OUTLINE, THROUGH (cut-outs) and DEPTH_<mm>
    // (pockets open on the top face, as deep as the model has them).
    let dxf = if router_layers {
        let text = String::from_utf8(dxf)
            .map_err(|e| PdmError::Internal(format!("flat pattern DXF is not UTF-8: {e}")))?;
        pdm_nesting::cnc_layers::relayer_solidcraft_flat(&text)
            .map_err(|e| PdmError::Validation(format!("flat pattern: {e}")))?
            .into_bytes()
    } else {
        dxf
    };
    let (sha, size) = store
        .put_content_addressed_repairing(&dxf)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size_i64 =
        i64::try_from(size).map_err(|_| PdmError::Validation("flat pattern too large".into()))?;
    pdm_db::upload_blob(pool, job.org_id, &sha, size_i64, &sha).await?;
    // Record a revision-bound artifact so laser nests can pin this exact version.
    // Provenance: an Onshape export's version carries the document and element
    // it came from in its commit message; the artifact records it with the DXF.
    let mut generator = if recognized {
        "solidcraft-cli sheet.recognize + sheet.export_dxf"
    } else {
        "solidcraft-cli sheet.export_dxf"
    }
    .to_string();
    if router_layers {
        generator.push_str(", router layers");
    }
    let notes = if version.commit_message.starts_with("Onshape ") {
        version.commit_message.clone()
    } else {
        "generated flat pattern".to_string()
    };
    // The output row's inputs. The rebuilt keys come only when SolidCraft
    // named a change, so the inputs of a plain design stay as they were.
    let mut inputs = serde_json::json!({
        "router_layers": router_layers,
        "design_source": if design_native { "native" } else { "converted" },
        "design_sha256": design_sha,
    });
    if let Some(map) = inputs.as_object_mut().filter(|_| !rebuilt.is_empty()) {
        map.insert(
            pdm_solidcraft_rebuilt::REBUILT_KEY.to_string(),
            serde_json::json!(rebuilt.lines),
        );
        map.insert(
            pdm_core::ItemOutput::INPUT_REBUILT_BODIES.to_string(),
            serde_json::json!(rebuilt.bodies),
        );
    }
    // With SolidCraft's texts, the output row is written before the artifact.
    // A nest can use the artifact at once, and it must see the warning.
    if !rebuilt.is_empty() {
        pdm_db::create_item_output(
            pool,
            job.org_id,
            source.item_id,
            pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF,
            &sha,
            size_i64,
            version_id,
            "generated",
            &generator,
            &inputs,
        )
        .await?;
    }
    pdm_db::create_flat_pattern_artifact(
        pool,
        job.org_id,
        source.item_id,
        version_id,
        &sha,
        size_i64,
        "generated",
        &generator,
        "mm",
        &notes,
    )
    .await?;
    // The recognized thickness fills the spec only when it is empty; a
    // hand-entered thickness stands.
    if let Some(thickness) = recognized_thickness {
        let _ = pdm_db::fill_sheet_metal_spec_missing(
            pool,
            job.org_id,
            source.item_id,
            None,
            Some(thickness),
        )
        .await;
    }
    if router_item {
        pdm_db::attach_onshape_router_pattern(pool, job.org_id, source.item_id, version_id, &sha)
            .await?;
    } else {
        // The item has one current flat pattern. A package of an older
        // released version must not replace the head's DXF with that older
        // geometry. The version-scoped artifact and output row are still written.
        let head_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM file_versions WHERE file_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(version.file_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?;
        if head_id == Some(version_id) {
            pdm_db::set_item_flat_pattern(pool, job.org_id, source.item_id, &sha).await?;
        }
    }
    // Record the output in the item's provenance registry (issue #86): the
    // exact version and the inputs the generator saw, so the Outputs tab can
    // show where it came from and mark it stale when they change. Best
    // effort, like the artifact row above. With SolidCraft's texts, the row
    // was written first, above.
    if rebuilt.is_empty() {
        let _ = pdm_db::create_item_output(
            pool,
            job.org_id,
            source.item_id,
            pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF,
            &sha,
            size_i64,
            version_id,
            "generated",
            &generator,
            &inputs,
        )
        .await;
    }
    if rebuilt.changes_bodies() {
        warn!(
            item = %source.item_id,
            version = %version_id,
            said = %rebuilt.said(),
            "SolidCraft rebuilt the design with another shape, so the flat pattern has the rebuilt shape"
        );
    } else if !rebuilt.is_empty() {
        info!(
            item = %source.item_id,
            version = %version_id,
            said = %rebuilt.said(),
            "SolidCraft rebuilt sketches of the design differently"
        );
    }
    info!(item = %source.item_id, version = %version_id, "flat pattern generated");
    Ok(())
}

/// The most time the filler copies of a nest may take, after its last solve.
const FILLER_TIME_LIMIT: Duration = Duration::from_secs(60);

/// `laser.nest`: run the pinned Sparrow engine to nest a stored laser nest,
/// validate the layout, and persist per-sheet DXF + preview + manifest blobs and
/// the placement rows. Idempotent: a terminal nest is not re-run.
async fn run_laser_nest(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let nest_id = job
        .payload
        .get("nest_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| PdmError::Validation("missing nest_id".into()))?;
    let org = job.org_id;
    let nest = pdm_db::get_laser_nest(pool, nest_id, org)
        .await?
        .ok_or_else(|| PdmError::NotFound("laser nest".into()))?;
    let org_defaults = pdm_db::get_org_nest_defaults(pool, org).await?;
    let router_layers = router_layers_on(cfg.router_layers, org_defaults.as_ref())
        || pdm_db::nest_includes_onshape_router_part(pool, org, nest_id).await?;
    // The sheet's mounting (hold-down) holes: the org's shop values, when it set them and the
    // nest keeps router layers. A nest with no complete set places no holes; the refusal is
    // recorded on each sheet's manifest entry so the nest detail can say why.
    let mut mount_settings: Option<pdm_nesting::mount::MountHoleSettings> = None;
    if router_layers
        && let Some(v) = org_defaults
            .as_ref()
            .and_then(|d| d.mount_holes.as_ref())
            .and_then(|inner| inner.as_ref())
    {
        match serde_json::from_value::<pdm_nesting::mount::MountHoleSettings>(v.clone()) {
            Ok(s) if s.validate().is_empty() => mount_settings = Some(s),
            Ok(s) => debug!(nest = %nest_id, "mounting holes skipped: incomplete settings ({:?})", s.validate()),
            Err(e) => warn!(nest = %nest_id, "mounting holes skipped: bad mountHoles settings: {e}"),
        }
    }
    if matches!(nest.status.as_str(), "completed" | "cancelled") {
        debug!(nest = %nest_id, "laser.nest skipped: already {}", nest.status);
        return Ok(());
    }
    let _ = pdm_db::set_laser_nest_status(pool, org, nest_id, "running", None).await;
    let _ = pdm_db::set_job_progress(pool, job.id, 20, "Reading parts").await;
    let sparrow_bin = cfg
        .sparrow_cli
        .clone()
        .ok_or_else(|| PdmError::Internal("laser.nest: PDM_SPARROW_CLI not configured".into()))?;

    let part_rows = pdm_db::list_laser_nest_parts(pool, nest_id, org).await?;
    let mut geom_parts: Vec<pdm_nesting::part::Part> = Vec::new();
    let mut lines: Vec<pdm_nesting::batch::NestLine> = Vec::new();
    let mut fillers: Vec<pdm_nesting::filler::FillerDemand> = Vec::new();
    let mut item_by_index: Vec<(Uuid, Uuid)> = Vec::new();
    let mut resolved_layers: Vec<(String, Vec<String>, Vec<String>, Vec<String>)> = Vec::new();
    for row in &part_rows {
        let blob = pdm_db::get_blob_by_sha(pool, org, &row.dxf_sha)
            .await?
            .ok_or_else(|| {
                PdmError::NotFound(format!("flat-pattern blob for {}", row.part_number))
            })?;
        let data = store
            .get_by_sha(&blob.sha256)
            .await
            .map_err(|e| PdmError::Storage(e.to_string()))?;
        let text = String::from_utf8(data).map_err(|e| {
            PdmError::Validation(format!(
                "{}: flat pattern is not UTF-8: {e}",
                row.part_number
            ))
        })?;
        let dxf = pdm_nesting::dxf::parse(&text)
            .map_err(|e| PdmError::Validation(format!("{}: {e}", row.part_number)))?;
        let prims = pdm_nesting::dxf::to_mm(&dxf, &row.unit, &nest.default_part_unit);
        // Resolve what each layer of this flat pattern does on this nest.
        // The part line's layer-roles plan is authoritative for the layers it
        // names — a blind layer's depth comes from the plan, not its name, and
        // a named DEPTH_ layer the plan calls "cut" is cut. Layers the plan
        // does not name fall back to the name-based detection. Without a plan:
        // "auto" follows flat-pattern conventions, or the single explicit cut
        // layer and its name-based blinds.
        let plan = row
            .layer_roles
            .as_ref()
            .map(|j| j.0.as_slice())
            .filter(|p| !p.is_empty());
        let (cut_layers, mark_layers, blind_layers) = match plan {
            Some(roles) => {
                let mut cut: Vec<String> = Vec::new();
                let mut mark: Vec<String> = Vec::new();
                let mut blind: Vec<String> = Vec::new();
                for r in roles {
                    match r.role.as_str() {
                        pdm_core::NestLayerRole::ROLE_CUT => cut.push(r.layer.clone()),
                        // A blind contour is still a cut contour (its edges
                        // shape the part); the blindness only keeps material
                        // under it and bars a mirrored placement.
                        pdm_core::NestLayerRole::ROLE_BLIND => {
                            cut.push(r.layer.clone());
                            blind.push(r.layer.clone());
                        }
                        pdm_core::NestLayerRole::ROLE_MARK => mark.push(r.layer.clone()),
                        // "ignore" (and anything odd): not nested.
                        _ => {}
                    }
                }
                // Layers the plan does not name fall back to the detection.
                let named: std::collections::HashSet<String> = roles
                    .iter()
                    .map(|r| r.layer.to_ascii_lowercase())
                    .collect();
                let (auto_cut, auto_mark) = pdm_nesting::part::auto_layers(&dxf, &[]);
                cut.extend(
                    auto_cut
                        .into_iter()
                        .filter(|l| !named.contains(&l.to_ascii_lowercase())),
                );
                mark.extend(
                    auto_mark
                        .into_iter()
                        .filter(|l| !named.contains(&l.to_ascii_lowercase())),
                );
                (cut, mark, blind)
            }
            None if row
                .layer_cut
                .eq_ignore_ascii_case(pdm_nesting::part::LAYER_CUT_AUTO) =>
            {
                let (c, m) = pdm_nesting::part::auto_layers(&dxf, &row.layers_mark.0);
                (c, m, Vec::new())
            }
            None => (
                vec![row.layer_cut.clone()],
                row.layers_mark.0.clone(),
                Vec::new(),
            ),
        };
        let has_plan = plan.is_some();
        resolved_layers.push((
            row.part_number.clone(),
            cut_layers.clone(),
            mark_layers.clone(),
            blind_layers.clone(),
        ));
        let mut assembled = if has_plan {
            pdm_nesting::part::assemble_with_blind(
                &prims,
                &cut_layers,
                &mark_layers,
                &blind_layers,
                nest.chord_tol_mm,
                nest.join_tol_mm,
                router_layers,
            )
        } else if router_layers {
            pdm_nesting::part::assemble_keeping_layers(
                &prims,
                &cut_layers,
                &mark_layers,
                nest.chord_tol_mm,
                nest.join_tol_mm,
            )
        } else {
            pdm_nesting::part::assemble(
                &prims,
                &cut_layers,
                &mark_layers,
                nest.chord_tol_mm,
                nest.join_tol_mm,
            )
        }
        .map_err(|e| PdmError::Validation(format!("{}: {:?}", row.part_number, e)))?;
        if assembled.parts.len() != 1 {
            return Err(PdmError::Validation(format!(
                "{}: expected exactly one outer island per part, found {}",
                row.part_number,
                assembled.parts.len()
            )));
        }
        // With router layers, a part with blind features (pockets) is machined
        // from its top face: a mirrored copy would put its pockets in the bottom
        // face. The part line's plan, when it has one, decides which layers are
        // blind; otherwise the DEPTH_<mm> names do.
        let blind = router_layers
            && if has_plan {
                assembled.parts[0].has_blind_features_in(&blind_layers)
            } else {
                assembled.parts[0].has_blind_features()
            };
        if blind && row.mirror {
            return Err(PdmError::Validation(format!(
                "{}: has blind features (pockets) machined from the top face, so it cannot be \
                 nested as a mirror image",
                row.part_number
            )));
        }
        item_by_index.push((row.item_id, row.file_version_id));
        let grain = match row.part_grain.as_str() {
            "along_length" => pdm_nesting::GrainDir::AlongLength,
            "along_width" => pdm_nesting::GrainDir::AlongWidth,
            _ => pdm_nesting::GrainDir::Any,
        };
        // A filler part is no demand: all its copies are filler copies.
        let (quantity, filler) = if row.filler {
            (0, row.quantity)
        } else {
            (row.quantity.max(1), row.filler_qty)
        };
        fillers.push(pdm_nesting::filler::FillerDemand {
            line: lines.len(),
            most: filler.max(0) as usize,
            first_copy: quantity as usize,
        });
        lines.push(pdm_nesting::batch::NestLine {
            part: geom_parts.len(),
            quantity: quantity as u64,
            allow_mirror: row.allow_mirror && !blind,
            grain,
            step_angle: row.step_angle,
            priority: row.priority,
            use_bounding_box: row.use_bounding_box,
            label: row.label.clone(),
        });
        // "mirror of the original" lines bake the reflection into the geometry.
        let part = assembled
            .parts
            .pop()
            .ok_or_else(|| PdmError::Validation("no part to nest".into()))?;
        let part = if row.mirror {
            pdm_nesting::part::mirror_part(&part)
        } else {
            part
        };
        geom_parts.push(part);
    }

    let sheet_grain = match nest.grain_direction.as_str() {
        "along_width" => pdm_nesting::GrainDir::AlongWidth,
        "any" => pdm_nesting::GrainDir::Any,
        _ => pdm_nesting::GrainDir::AlongLength,
    };
    // Spacing: the new directional values win; legacy nests (0023 backfill)
    // fall back to the uniform part_gap.
    let (gap_x, gap_y) = if nest.spacing_x_mm > 0.0 || nest.spacing_y_mm > 0.0 {
        (nest.spacing_x_mm, nest.spacing_y_mm)
    } else {
        (nest.part_gap_mm, nest.part_gap_mm)
    };
    let nesting_corner = match nest.nesting_corner.as_str() {
        "lower_right" => pdm_nesting::NestingCorner::LowerRight,
        "upper_left" => pdm_nesting::NestingCorner::UpperLeft,
        "upper_right" => pdm_nesting::NestingCorner::UpperRight,
        _ => pdm_nesting::NestingCorner::LowerLeft,
    };
    let ncfg = pdm_nesting::NestConfig {
        stock_width: nest.stock_width_mm,
        stock_height: nest.stock_height_mm,
        edge_margin: nest.edge_margin_mm,
        gap_x,
        gap_y,
        sheet_grain,
        nesting_corner,
        origin: pdm_nesting::geom::Point::new(nest.origin_x_mm, nest.origin_y_mm),
        add_part_labels: nest.add_part_labels,
        chord_tol: nest.chord_tol_mm,
        join_tol: nest.join_tol_mm,
        time_budget_sec: nest.time_budget_sec.max(0) as u32,
        attempt_limit_sec: nest.attempt_limit_sec.max(0) as u32,
        max_sheets: nest.max_sheets.max(0) as u32,
        allowed_rotations: nest.allowed_rotations.0.clone(),
        nest_in_cutouts: nest.nest_in_cutouts,
        extra_tries: cfg.nest_extra_tries,
        ..Default::default()
    };

    let bin = sparrow_bin.clone();
    let seed = nest.seed;
    let parts = std::mem::take(&mut geom_parts);
    let lines = std::mem::take(&mut lines);
    let detected = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .min(8);
    // A saved core limit caps the solver. Unset keeps the previous ceiling of
    // eight workers so a large machine does not start more than it used to.
    let workers = if cfg.cpu_cores == 0 {
        detected
    } else {
        cfg.cpu_cores.min(detected).max(1)
    };
    let cpu_cores = cfg.cpu_cores;
    if cancel.is_set() {
        return Err(PdmError::Cancelled);
    }
    let _ = pdm_db::set_job_progress(pool, job.id, 40, "Solving layout").await;
    // Sheet-size definitions to work through in order. Legacy nests (no defs)
    // use the single stock size.
    let sheet_defs: Vec<pdm_core::SheetDef> = if nest.sheet_defs.0.is_empty() {
        vec![pdm_core::SheetDef {
            width_mm: nest.stock_width_mm,
            length_mm: nest.stock_height_mm,
            quantity: None,
        }]
    } else {
        nest.sheet_defs.0.clone()
    };
    let solve_defs = sheet_defs.clone();
    let solve_lines0 = lines.clone();
    let solve_parts = parts.clone();
    let base_cfg = ncfg.clone();
    let solve_bin = bin.clone();
    // The end flag, so the blocking solver can stop between sheet sizes and
    // kill its sparrow process mid-solve.
    let solve_cancel = cancel.flag.clone();
    let solve_mounts = mount_settings.clone();
    let solve = tokio::task::spawn_blocking(move || {
        // Every log line of the solve names the nest.
        let _nest_span = tracing::info_span!("laser.nest", nest = %nest_id).entered();
        let mut remaining: Vec<u64> = solve_lines0.iter().map(|l| l.quantity).collect();
        // (sheet, its stock width/length) — sheets may come from different
        // definitions.
        let mut all_sheets: Vec<(pdm_nesting::batch::BatchSheet, (f64, f64))> = Vec::new();
        for def in &solve_defs {
            if remaining.iter().all(|&q| q == 0) {
                break;
            }
            if solve_cancel.load(Ordering::Relaxed) {
                return Err(pdm_nesting::batch::BatchError::Solver(
                    pdm_nesting::solver::SolverError::Ended,
                ));
            }
            let mut def_cfg = base_cfg.clone();
            def_cfg.stock_width = def.width_mm;
            def_cfg.stock_height = def.length_mm;
            // Per-size sheet cap: the requested quantity, else the run's
            // max_sheets.
            let cap = def
                .quantity
                .map(|q| q.max(0) as u32)
                .unwrap_or(base_cfg.max_sheets);
            def_cfg.max_sheets = cap.max(1).min(base_cfg.max_sheets.max(1));
            // Keep fulfilled lines at zero quantity so placement and host indices
            // still match the geometry, demand counters, and export metadata.
            let def_lines: Vec<pdm_nesting::batch::NestLine> = solve_lines0
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let mut l = l.clone();
                    l.quantity = remaining[i];
                    l
                })
                .collect();
            let oracle = |inst: &pdm_nesting::solver::SolverInstance| {
                run_sparrow_blocking(
                    &solve_bin,
                    inst,
                    seed,
                    base_cfg.attempt_limit_sec,
                    workers,
                    cpu_cores,
                    &solve_cancel,
                )
            };
            let dims = (def.width_mm, def.length_mm);
            let mut take = |sheets: Vec<pdm_nesting::batch::BatchSheet>| {
                for s in &sheets {
                    for c in &s.copies {
                        remaining[c.part] = remaining[c.part].saturating_sub(1);
                    }
                }
                all_sheets.extend(sheets.into_iter().map(|s| (s, dims)));
            };
            match pdm_nesting::batch::run_batch(&def_lines, &solve_parts, &def_cfg, oracle) {
                Ok(sheets) => take(sheets),
                Err(pdm_nesting::batch::BatchError::Partial { placed, .. }) => {
                    // A killed sparrow reads as a partial solve: stop when the
                    // nest was ended instead of trying the next size.
                    if solve_cancel.load(Ordering::Relaxed) {
                        return Err(pdm_nesting::batch::BatchError::Solver(
                            pdm_nesting::solver::SolverError::Ended,
                        ));
                    }
                    take(placed)
                }
                // A part that does not fit this size may fit a later, larger
                // definition — skip this one.
                Err(pdm_nesting::batch::BatchError::OversizedPart(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if remaining.iter().any(|&q| q > 0) {
            let unplaced: u64 = remaining.iter().sum();
            let placed: Vec<_> = all_sheets.iter().map(|(s, _)| s.clone()).collect();
            return Err(pdm_nesting::batch::BatchError::Partial {
                remaining: unplaced as usize,
                sheets: all_sheets.len(),
                placed,
            });
        }
        // Mounting holes: placed clear of every part's outside cut, before the filler copies, so
        // that fillers never take the room the hold-down screws need.
        let mut mounts: Vec<Option<pdm_nesting::mount::MountPlacement>> = all_sheets
            .iter()
            .map(|(sheet, dims)| match &solve_mounts {
                Some(ms) => Some(pdm_nesting::mount::place_mount_holes(&sheet.layout, &solve_parts, *dims, ms)),
                // A router sheet with no usable mounting-hole settings gets a refusal entry, so
                // the nest detail says why no holes were placed.
                None if router_layers => Some(pdm_nesting::mount::MountPlacement {
                    holes: Vec::new(),
                    achieved_clearance: None,
                    enough_room: false,
                    note: Some(
                        "mounting holes were not placed: no complete mounting-hole settings are set for this organization (Settings › Nesting defaults)".into(),
                    ),
                }),
                None => None,
            })
            .collect();
        // Filler copies take what is left. They are optional: the time limit only ends the fill.
        let deadline = std::time::Instant::now() + FILLER_TIME_LIMIT;
        let clearance = solve_mounts.as_ref().map_or(0.0, |ms| ms.clearance());
        let mut fill: Vec<pdm_nesting::filler::FillSheet<'_>> = all_sheets
            .iter_mut()
            .zip(&mounts)
            .map(|((sheet, dims), m)| pdm_nesting::filler::FillSheet {
                sheet,
                stock: *dims,
                mounts: m.as_ref().map(|m| (m, clearance)),
            })
            .collect();
        let filled = pdm_nesting::filler::fill_sheets(
            &mut fill,
            &fillers,
            &solve_lines0,
            &solve_parts,
            &base_cfg,
            &|| solve_cancel.load(Ordering::Relaxed) || std::time::Instant::now() >= deadline,
        )?;
        if filled > 0 {
            info!(copies = filled, "filler copies placed");
            for ((sheet, _), m) in all_sheets.iter().zip(mounts.iter_mut()) {
                if let Some(m) = m {
                    pdm_nesting::mount::remeasure_clearance(m, &sheet.layout, &solve_parts);
                }
            }
        }
        Ok((all_sheets, mounts))
    })
    .await
    .map_err(|e| PdmError::Internal(format!("nest spawn_blocking: {e}")))?;
    if cancel.is_set() {
        return Err(PdmError::Cancelled);
    }
    let (solve, sheet_mounts) = solve.map_err(|e| PdmError::Internal(e.to_string()))?;
    let _ = pdm_db::set_job_progress(pool, job.id, 75, "Writing sheets").await;

    // Per-line labels (part_index = line order = part_rows order).
    let labels: Vec<String> = part_rows.iter().map(|r| r.label.clone()).collect();
    let mut sheet_rows = Vec::new();
    for (idx, (sheet, (sw, sh))) in solve.iter().enumerate() {
        let nsheet = pdm_db::create_laser_nest_sheet(pool, org, nest_id, idx as i32).await?;
        // Export with this sheet's own stock size (definitions may differ).
        let mut sheet_cfg = ncfg.clone();
        sheet_cfg.stock_width = *sw;
        sheet_cfg.stock_height = *sh;
        // The mounting holes go on the MOUNT layer.
        let dxf_text = match &sheet_mounts[idx] {
            Some(m) => {
                if !m.enough_room {
                    debug!(nest = %nest_id, sheet = idx, "mounting holes: {}", m.note.as_deref().unwrap_or("no room"));
                }
                pdm_nesting::sheet::export_sheet_dxf_mounted(&sheet.layout, &parts, &labels, &sheet_cfg, Some(m))
            }
            None => pdm_nesting::sheet::export_sheet_dxf(&sheet.layout, &parts, &labels, &sheet_cfg),
        };
        let (dxf_sha, dxf_size) = put_bytes(store, pool, org, dxf_text.as_bytes()).await?;
        let svg_text =
            pdm_nesting::sheet::export_sheet_svg(&sheet.layout, &parts, &labels, &sheet_cfg);
        let (svg_sha, _) = put_bytes(store, pool, org, svg_text.as_bytes()).await?;
        for pl in &sheet.layout.placements {
            let (item_id, file_version_id) = item_by_index[pl.part_index];
            pdm_db::insert_laser_nest_placement(
                pool,
                org,
                nsheet.id,
                nest_id,
                pl.part_index as i32,
                pl.copy_index as i32,
                item_id,
                file_version_id,
                pl.transform.reflected,
                pl.transform.rotation_deg,
                pl.transform.tx,
                pl.transform.ty,
                pl.host.as_ref().map(|h| h.part_index as i32),
                pl.host.as_ref().map(|h| h.copy_index as i32),
                pl.host.as_ref().map(|h| h.hole as i32),
            )
            .await?;
        }
        pdm_db::set_laser_nest_sheet_output(
            pool,
            org,
            nsheet.id,
            &dxf_sha,
            dxf_size,
            Some(&svg_sha),
            Some(sheet.strip_width),
            Some(sheet.layout.utilization),
            None,
            None,
            sheet.layout.placements.len() as i32,
        )
        .await?;
        sheet_rows.push(nsheet);
    }

    // Manifest (provenance + full settings + outputs).
    let manifest = nest_manifest(
        &nest,
        &part_rows,
        &resolved_layers,
        &sheet_rows,
        &solve,
        &sheet_mounts,
        mount_settings.as_ref().map(|settings| settings.outside_tool_diameter),
        seed,
        &bin,
    );
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| PdmError::Internal(e.to_string()))?;
    let (manifest_sha, _) = put_bytes(store, pool, org, &manifest_bytes).await?;
    // Kept on the nest, so the package can carry it.
    pdm_db::set_laser_nest_manifest(pool, org, nest_id, &manifest_sha).await?;

    // Recheck staleness: a source version that is no longer the head invalidates
    // the result (without rewriting it).
    let stale = stale_versions(pool, org, &part_rows).await?;
    let _ = pdm_db::set_laser_nest_status(pool, org, nest_id, "completed", None).await;
    for (version_id, reason) in &stale {
        let _ = pdm_db::mark_laser_nests_stale_for_version(pool, org, *version_id, reason).await;
    }
    info!(
        nest = %nest_id,
        sheets = solve.len(),
        stale = !stale.is_empty(),
        "laser nest completed"
    );
    Ok(())
}

/// Store a content-addressed byte blob and record it in the DB.
async fn put_bytes(
    store: &Arc<BlobStore>,
    pool: &PgPool,
    org: Uuid,
    bytes: &[u8],
) -> Result<(String, i64), PdmError> {
    let (sha, size) = store
        .put_content_addressed(bytes)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size_i64 =
        i64::try_from(size).map_err(|_| PdmError::Validation("artifact too large".into()))?;
    pdm_db::upload_blob(pool, org, &sha, size_i64, &sha).await?;
    Ok((sha, size_i64))
}

/// The arguments of one sparrow run. A retry of a refused layout (`extra_try` above 0) uses the
/// seed plus `extra_try`, and the `-x` flag, which stops the solve when nothing improves. The first
/// try gets the arguments it always had.
fn sparrow_args(
    input: &std::path::Path,
    extra_try: u32,
    seed: Option<i64>,
    attempt_limit: u32,
    workers: u32,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-i".into(),
        input.into(),
        "-t".into(),
        attempt_limit.to_string().into(),
    ];
    let seed = match seed {
        Some(s) if extra_try > 0 => {
            let n = i64::from(extra_try);
            Some(s.checked_add(n).unwrap_or(n))
        }
        other => other,
    };
    if let Some(s) = seed {
        args.push("-s".into());
        args.push(s.to_string().into());
    }
    if workers > 0 {
        args.push("--workers".into());
        args.push(workers.to_string().into());
    }
    if extra_try > 0 {
        args.push("-x".into());
    }
    args
}

/// Run the pinned sparrow binary on one instance, synchronously (called inside
/// `spawn_blocking`). Returns the parsed solution; `SolverError::Ended` when
/// the nest was ended mid-solve (the process was killed).
fn run_sparrow_blocking(
    bin: &str,
    inst: &pdm_nesting::solver::SolverInstance,
    seed: Option<i64>,
    attempt_limit: u32,
    workers: u32,
    cpu_cores: u32,
    cancel: &AtomicBool,
) -> Result<pdm_nesting::solver::SolverSolution, pdm_nesting::solver::SolverError> {
    use pdm_nesting::solver::SolverError;
    use std::process::Stdio;
    let work = tempfile::TempDir::new().map_err(|e| SolverError::Malformed(e.to_string()))?;
    std::fs::create_dir_all(work.path().join("output"))
        .map_err(|e| SolverError::Malformed(e.to_string()))?;
    let input = work.path().join("inst.json");
    std::fs::write(&input, inst.to_json()).map_err(|e| SolverError::Malformed(e.to_string()))?;
    let mut cmd = std::process::Command::new(bin);
    apply_cpu_limit_std(&mut cmd, cpu_cores);
    cmd.args(sparrow_args(
        &input,
        inst.extra_try,
        seed,
        attempt_limit,
        workers,
    ));
    cmd.current_dir(work.path());
    // stderr goes to a file, so a killed solve never leaves the child blocked
    // on a full pipe; stdout is unused.
    let stderr_path = work.path().join("sparrow.err");
    let stderr_file =
        std::fs::File::create(&stderr_path).map_err(|e| SolverError::Malformed(e.to_string()))?;
    cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));
    let mut child = cmd
        .spawn()
        .map_err(|e| SolverError::Malformed(format!("spawn sparrow: {e}")))?;
    // Poll the exit status while the nest's end request is watched, so a solve
    // that is running can be killed promptly.
    let status = loop {
        match child
            .try_wait()
            .map_err(|e| SolverError::Malformed(format!("wait sparrow: {e}")))?
        {
            Some(status) => break status,
            None => {
                if cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SolverError::Ended);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    };
    if !status.success() {
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        let line = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no stderr");
        return Err(SolverError::Malformed(format!("sparrow failed: {line}")));
    }
    let json_path = work
        .path()
        .join("output")
        .join(format!("final_{}.json", inst.name));
    let text = std::fs::read_to_string(&json_path)
        .map_err(|e| SolverError::Malformed(format!("no final json: {e}")))?;
    pdm_nesting::solver::parse_solution(&text)
}

/// For each part, the referenced version is stale if it is no longer the item's
/// head version. Returns (version_id, reason) for every stale part.
async fn stale_versions(
    pool: &PgPool,
    org: Uuid,
    part_rows: &[pdm_core::LaserNestPart],
) -> Result<Vec<(Uuid, String)>, PdmError> {
    let mut out = Vec::new();
    for row in part_rows {
        let file = match pdm_db::get_file(pool, row.item_id).await? {
            Some(f) => f,
            None => continue,
        };
        let head = match pdm_db::get_head_version(pool, file.id).await? {
            Some(h) => h,
            None => continue,
        };
        if head.id != row.file_version_id {
            out.push((
                row.file_version_id,
                format!(
                    "source version for {} is no longer the head (now V{}-R{})",
                    row.part_number, head.version, head.revision
                ),
            ));
        }
    }
    let _ = org;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn nest_manifest(
    nest: &pdm_core::LaserNest,
    part_rows: &[pdm_core::LaserNestPart],
    resolved_layers: &[(String, Vec<String>, Vec<String>, Vec<String>)],
    sheet_rows: &[pdm_core::LaserNestSheet],
    solve: &[(pdm_nesting::batch::BatchSheet, (f64, f64))],
    sheet_mounts: &[Option<pdm_nesting::mount::MountPlacement>],
    mount_outside_tool_mm: Option<f64>,
    seed: Option<i64>,
    bin: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": "pdm.laserNestManifest",
        "version": 1,
        "nest": {
            "id": nest.id,
            "name": nest.name,
            // Written only when the run has solved every sheet. `nest` is the row as read at
            // the start of the run, so its own status would still say "queued".
            "status": "completed",
            "material": nest.material,
            "thickness_mm": nest.thickness_mm,
            "stock_mm": { "width": nest.stock_width_mm, "length": nest.stock_height_mm },
            "edge_margin_mm": nest.edge_margin_mm,
            "part_gap_mm": nest.part_gap_mm,
            "spacing_x_mm": nest.spacing_x_mm,
            "spacing_y_mm": nest.spacing_y_mm,
            "grain_direction": nest.grain_direction,
            "nesting_corner": nest.nesting_corner,
            "origin_mm": { "x": nest.origin_x_mm, "y": nest.origin_y_mm },
            "sheet_sheet_distance_mm": nest.sheet_sheet_distance_mm,
            "guillotine": nest.guillotine,
            "add_part_labels": nest.add_part_labels,
            "fill_direction": nest.fill_direction,
            "auto_sheet_origins": nest.auto_sheet_origins,
            "fill_all_sheets": nest.fill_all_sheets,
            "optimized_pairs": nest.optimized_pairs,
            "nest_in_cutouts": nest.nest_in_cutouts,
            "chord_tol_mm": nest.chord_tol_mm,
            "join_tol_mm": nest.join_tol_mm,
            "default_part_unit": nest.default_part_unit,
            "allowed_rotations": nest.allowed_rotations,
            "seed": seed,
            "solver_version": nest.solver_version,
            "engine_build": nest.engine_build,
        },
        "parts": part_rows.iter().enumerate().map(|(i, p)| {
            let (rl_cut, rl_mark, rl_blind) = resolved_layers
                .get(i)
                .map(|(_, c, m, b)| (c.clone(), m.clone(), b.clone()))
                .unwrap_or_else(|| (vec![p.layer_cut.clone()], p.layers_mark.0.clone(), Vec::new()));
            serde_json::json!({
                "item_id": p.item_id,
                "file_version_id": p.file_version_id,
                "part_number": p.part_number,
                "revision": p.revision_label,
                "dxf_sha": p.dxf_sha,
                "quantity": p.quantity,
                "layer_cut": p.layer_cut,
                "layers_mark": p.layers_mark,
                "layer_roles": p.layer_roles,
                "resolved_cut_layers": rl_cut,
                "resolved_mark_layers": rl_mark,
                "resolved_blind_layers": rl_blind,
                "unit": p.unit,
                "mirror": p.mirror,
                "allow_mirror": p.allow_mirror,
                "part_grain": p.part_grain,
                "step_angle": p.step_angle,
                "priority": p.priority,
                "label": p.label,
                "use_bounding_box": p.use_bounding_box,
                "common_edge": p.common_edge,
                "min_qty": p.min_qty,
                "filler_qty": p.filler_qty,
                "filler": p.filler,
            })
        }).collect::<Vec<_>>(),
        "sheet_defs": nest.sheet_defs,
        "sheets": sheet_rows.iter().zip(solve.iter()).zip(sheet_mounts.iter()).map(|((row, (s, dims)), mounts)| serde_json::json!({
            "sheet_index": row.sheet_index,
            "dxf_sha": row.dxf_sha,
            "preview_sha": row.preview_sha,
            "stock_mm": { "width": dims.0, "length": dims.1 },
            "strip_width_mm": s.strip_width,
            "utilization": s.layout.utilization,
            "placed_count": s.layout.placements.len(),
            // Solves the accepted layout of this sheet took (more than 1 after a refused layout).
            "solver_tries": s.tries,
            // The sheet's mounting holes (the `MOUNT` layer of the DXF), with what the placement
            // achieved; `null` when the nest placed none on this sheet.
            "mounts": mounts.as_ref().map(|m| serde_json::json!({
                "layer": pdm_nesting::cnc_layers::MOUNT,
                "holes": m.holes.iter().map(|h| serde_json::json!({
                    "x": h.x,
                    "y": h.y,
                    "diameter_mm": h.diameter,
                })).collect::<Vec<_>>(),
                "achieved_clearance_mm": m.achieved_clearance,
                "outside_tool_diameter_mm": mount_outside_tool_mm,
                "enough_room": m.enough_room,
                "note": m.note,
            })),
            "placements": s.layout.placements.iter().map(|pl| serde_json::json!({
                "part_index": pl.part_index,
                "copy_index": pl.copy_index,
                "reflected": pl.transform.reflected,
                "rotation_deg": pl.transform.rotation_deg,
                "tx": pl.transform.tx,
                "ty": pl.transform.ty,
                "nested_in": pl.host.as_ref().map(|h| serde_json::json!({
                    "part_index": h.part_index,
                    "copy_index": h.copy_index,
                    "hole_index": h.hole,
                })),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "engine": { "binary": bin }
    })
}

/// A CLI failure. `Fatal`: the CLI ran and refused the file (or wrote nothing) —
/// the version records the reason and the preview stops there. `Transient`:
/// the CLI could not be run at all; the job's normal retry applies.
/// `Cancelled`: the job was ended and the CLI was killed; no retry.
#[derive(Debug)]
enum CliFailure {
    Fatal(String),
    Transient(String),
    Cancelled,
}

/// The CLI's error line, capped: what a version's `thumbnail_error` shows.
fn cli_error_line(stderr: &[u8], stdout: &[u8]) -> String {
    let line = |bytes: &[u8]| -> Option<String> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        text.lines()
            .find(|l| !l.trim().is_empty())
            .map(str::to_string)
    };
    line(stderr)
        .or_else(|| line(stdout))
        .unwrap_or_else(|| "the CLI gave no error output".into())
        .chars()
        .take(300)
        .collect()
}

// Conversion output must never alias an uploaded STEP input. Output cleanup
// runs before conversion, including when the committed file already is STEP.
fn converted_step_path(job_id: Uuid) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("pdm-job-{job_id}-converted.step"))
}

/// `solvecraft-cli snapshot <in> --out <png>`: the PNG bytes.
async fn gpu_policy_for(pool: &PgPool, org_id: Uuid) -> String {
    match pdm_db::get_gpu_policy(pool, org_id).await {
        Ok(p) => p,
        Err(_) => "auto".into(),
    }
}

async fn cli_snapshot(
    cli: &str,
    in_path: &std::path::Path,
    out_png: &std::path::Path,
    gpu_policy: &str,
    style: &str,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<Vec<u8>, CliFailure> {
    match cli_snapshot_attempt(
        cli, in_path, out_png, gpu_policy, style, false, cpu_cores, cancel,
    )
    .await
    {
        Err(CliFailure::Fatal(message))
            if style == "transparent"
                && message.contains(
                    "product image exceeds its triangle/appearance/polyline admission cap",
                ) =>
        {
            match cli_snapshot_attempt(
                cli, in_path, out_png, gpu_policy, "viewport", true, cpu_cores, cancel,
            )
            .await
            {
                Ok(png) => Ok(png),
                Err(CliFailure::Fatal(fallback)) => Err(CliFailure::Fatal(format!(
                    "{message}; coarse viewport fallback failed: {fallback}"
                ))),
                Err(e) => Err(e),
            }
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)] // one per CLI flag the two preview backends take
async fn cli_snapshot_attempt(
    cli: &str,
    in_path: &std::path::Path,
    out_png: &std::path::Path,
    gpu_policy: &str,
    style: &str,
    coarse: bool,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<Vec<u8>, CliFailure> {
    let mut command = tokio::process::Command::new(cli);
    apply_cpu_limit(&mut command, cpu_cores);
    command.kill_on_drop(true).env("SOLIDCRAFT_GPU", gpu_policy);
    let transparent_snapshot = style == "transparent-snapshot";
    if style == "viewport" || transparent_snapshot {
        command.arg("snapshot").arg(in_path).args(["--view", "iso"]);
        if coarse || transparent_snapshot {
            command.args(["--quality", "coarse", "--no-grid", "--no-axes"]);
        }
        if transparent_snapshot {
            command.arg("--transparent");
        }
    } else {
        // The product renderer writes real straight-alpha PNG pixels. No color
        // keying: white parts and holes retain their correct material/coverage.
        command.arg("render").arg(in_path).args([
            "--transparent",
            "--overwrite",
            "--timeout",
            "60",
        ]);
    }
    let timeout = if transparent_snapshot { 300 } else { 90 };
    let res = match run_process(
        command
            .arg("--out")
            .arg(out_png)
            .args(["--width", "512", "--height", "512"]),
        Some(Duration::from_secs(timeout)),
        cancel,
    )
    .await
    {
        Ok(ProcessRun::Output(res)) => res,
        Ok(ProcessRun::TimedOut) => {
            return Err(CliFailure::Transient("preview renderer timed out".into()));
        }
        Err(PdmError::Cancelled) => return Err(CliFailure::Cancelled),
        Err(e) => return Err(CliFailure::Transient(e.to_string())),
    };
    if !res.status.success() {
        let _ = std::fs::remove_file(out_png);
        return Err(CliFailure::Fatal(format!(
            "SolidCraft preview renderer failed: {}",
            cli_error_line(&res.stderr, &res.stdout)
        )));
    }
    match std::fs::read(out_png) {
        Ok(png) if !png.is_empty() => {
            let _ = std::fs::remove_file(out_png);
            Ok(png)
        }
        Ok(_) => {
            let _ = std::fs::remove_file(out_png);
            Err(CliFailure::Fatal(
                "solvecraft-cli snapshot wrote an empty PNG".into(),
            ))
        }
        Err(e) => Err(CliFailure::Transient(format!(
            "reading the snapshot PNG: {e}"
        ))),
    }
}

/// `solvecraft-cli convert <in> --out <step>`: leaves the restated STEP on disk
/// at `out_step` (the caller snapshots it and cleans both files up).
async fn cli_convert(
    cli: &str,
    in_path: &std::path::Path,
    out_step: &std::path::Path,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<(), CliFailure> {
    let mut convert = limited_command(cli, cpu_cores);
    convert
        .kill_on_drop(true)
        .arg("run")
        .arg(in_path)
        .arg("--out")
        .arg(out_step)
        .arg("--quiet");
    let res = match run_process(&mut convert, Some(Duration::from_secs(120)), cancel).await {
        Ok(ProcessRun::Output(res)) => res,
        Ok(ProcessRun::TimedOut) => {
            return Err(CliFailure::Transient("STEP conversion timed out".into()));
        }
        Err(PdmError::Cancelled) => return Err(CliFailure::Cancelled),
        Err(e) => return Err(CliFailure::Transient(e.to_string())),
    };
    if !res.status.success() {
        let _ = std::fs::remove_file(out_step);
        return Err(CliFailure::Fatal(format!(
            "solvecraft-cli convert failed: {}",
            cli_error_line(&res.stderr, &res.stdout)
        )));
    }
    match std::fs::metadata(out_step).map(|m| m.len()) {
        Ok(n) if n > 0 => Ok(()),
        Ok(_) => {
            let _ = std::fs::remove_file(out_step);
            Err(CliFailure::Fatal(
                "solvecraft-cli convert wrote an empty STEP".into(),
            ))
        }
        Err(e) => Err(CliFailure::Transient(format!(
            "reading the converted STEP: {e}"
        ))),
    }
}

/// `solvecraft-cli run <in> --out <model.obj>`: the exported OBJ bytes. The
/// engine's `file.export` picks the format from the output extension, so the
/// same command exports STEP, STL, 3MF and URDF too; this job only asks for
/// OBJ (the web viewer's format). Tessellating a large assembly can be slow,
/// so the budget is wider than the STEP conversion's.
async fn cli_export(
    cli: &str,
    in_path: &std::path::Path,
    out_obj: &std::path::Path,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<Vec<u8>, CliFailure> {
    let mut command = limited_command(cli, cpu_cores);
    command
        .kill_on_drop(true)
        .arg("run")
        .arg(in_path)
        .arg("--out")
        .arg(out_obj)
        .arg("--quiet");
    let res = match run_process(&mut command, Some(Duration::from_secs(300)), cancel).await {
        Ok(ProcessRun::Output(res)) => res,
        Ok(ProcessRun::TimedOut) => {
            return Err(CliFailure::Transient("model export timed out".into()));
        }
        Err(PdmError::Cancelled) => return Err(CliFailure::Cancelled),
        Err(e) => return Err(CliFailure::Transient(e.to_string())),
    };
    if !res.status.success() {
        let _ = std::fs::remove_file(out_obj);
        return Err(CliFailure::Fatal(format!(
            "solvecraft-cli model export failed: {}",
            cli_error_line(&res.stderr, &res.stdout)
        )));
    }
    match std::fs::read(out_obj) {
        Ok(obj) if !obj.is_empty() => {
            let _ = std::fs::remove_file(out_obj);
            Ok(obj)
        }
        Ok(_) => {
            let _ = std::fs::remove_file(out_obj);
            Err(CliFailure::Fatal(
                "solvecraft-cli model export wrote an empty OBJ".into(),
            ))
        }
        Err(e) => Err(CliFailure::Transient(format!(
            "reading the exported OBJ: {e}"
        ))),
    }
}

/// Render a PNG thumbnail of the committed blob and store it as a
/// content-addressed blob; returns `(sha256, size)`.
///
/// The file's real extension decides how the CLI opens it:
/// - CAD files the CLI opens directly (designs, STEP/IGES, FreeCAD, Rhino,
///   Inventor, meshes) are snapshotted as-is;
/// - B-rep CAD the CLI reads only through a conversion (SolidWorks, CATIA,
///   NX, …) — and anything whose direct snapshot failed — is restated to STEP
///   first, then the STEP is snapshotted;
/// - a file the CLI refuses both ways records the reason on the version
///   (`thumbnail_error`) and the job completes, so the portal shows why there
///   is no image instead of a silently-dead job;
/// - non-CAD files (documents, images, …) keep a clean "no preview" state.
///
/// `Ok(None)` without an error is the skipped case: the CLI is not configured,
/// or the file type is not a CAD one.
async fn render_preview(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<Option<(String, i64)>, PdmError> {
    let version_id = version_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing version_id in job payload".into()))?;

    let Some(cli) = cfg.solve_cli.as_deref() else {
        debug!(version = %version_id, "preview.render skipped: solvecraft-cli not configured");
        return Ok(None);
    };
    if !cad_cli_tool_enabled(pool).await {
        debug!(
            version = %version_id,
            "preview.render skipped: SolidCraft CLI is turned off in Settings › System"
        );
        return Ok(None);
    }

    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("version {version_id}")))?;
    let file = committed_file(pool, job).await?;
    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("blob for version".into()))?;

    let plan = if file.ext.is_empty() {
        pdm_core::PreviewPlan::Direct
    } else {
        pdm_core::preview_plan(&file.filename)
    };
    if matches!(plan, pdm_core::PreviewPlan::Skip) {
        debug!(version = %version_id, filename = %file.filename, "preview.render: not a CAD file the CLI opens; no preview recorded");
        return Ok(None);
    }

    let data = store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    // The real extension in the temp name: a `.step` written `.solvecraft`
    // would be misread as a design.
    let ext = if file.ext.is_empty() {
        "solvecraft"
    } else {
        file.ext.as_str()
    };
    let tmp_in = std::env::temp_dir().join(format!("pdm-job-{job_id}.{ext}", job_id = job.id));
    let out_png = std::env::temp_dir().join(format!("pdm-job-{job_id}.png", job_id = job.id));
    let tmp_step = converted_step_path(job.id);
    std::fs::write(&tmp_in, &data).map_err(|e| PdmError::Storage(e.to_string()))?;
    let _ = std::fs::remove_file(&out_png);
    let _ = std::fs::remove_file(&tmp_step);

    let gpu_policy = gpu_policy_for(pool, job.org_id).await;
    let style = pdm_db::get_preview_style(pool, job.org_id).await?;
    let style = if style == "transparent"
        && std::env::var("PDM_GPU_TRANSPARENT_PREVIEWS").as_deref() == Ok("1")
    {
        "transparent-snapshot"
    } else {
        &style
    };
    let png = match cli_snapshot(cli, &tmp_in, &out_png, &gpu_policy, style, cfg.cpu_cores, cancel)
        .await
    {
        Ok(png) => png,
        Err(CliFailure::Fatal(direct_err)) => {
            // The CLI could not open the file as-is: for the B-rep CAD formats
            // it restates as STEP, try `convert` and snapshot the STEP instead.
            // (For its own designs and meshes the fallback is not taken — the
            // direct error is what gets recorded.)
            let convertible = matches!(plan, pdm_core::PreviewPlan::Convert)
                || pdm_core::CAD_CONVERT_EXTS.contains(&ext);
            if !convertible {
                let _ = std::fs::remove_file(&tmp_in);
                let _ = std::fs::remove_file(&out_png);
                return fatal_preview(pool, version_id, CliFailure::Fatal(direct_err)).await;
            }
            let via_step = match cli_convert(cli, &tmp_in, &tmp_step, cfg.cpu_cores, cancel).await {
                Ok(()) => {
                    cli_snapshot(
                        cli,
                        &tmp_step,
                        &out_png,
                        &gpu_policy,
                        style,
                        cfg.cpu_cores,
                        cancel,
                    )
                    .await
                }
                Err(CliFailure::Fatal(convert_err)) => Err(CliFailure::Fatal(format!(
                    "the CLI could not open or convert this .{ext} file — {convert_err} (opening it directly: {direct_err})"
                ))),
                Err(e) => Err(e),
            };
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&tmp_step);
            match via_step {
                Ok(png) => {
                    let _ = std::fs::remove_file(&out_png);
                    png
                }
                Err(CliFailure::Cancelled) => {
                    let _ = std::fs::remove_file(&out_png);
                    return Err(PdmError::Cancelled);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out_png);
                    return fatal_preview(pool, version_id, e).await;
                }
            }
        }
        Err(CliFailure::Cancelled) => {
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&out_png);
            let _ = std::fs::remove_file(&tmp_step);
            return Err(PdmError::Cancelled);
        }
        Err(CliFailure::Transient(e)) => {
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&out_png);
            let _ = std::fs::remove_file(&tmp_step);
            return Err(PdmError::Internal(e));
        }
    };
    let _ = std::fs::remove_file(&tmp_in);
    let _ = std::fs::remove_file(&out_png);
    let _ = std::fs::remove_file(&tmp_step);

    let (sha, size) = store
        .put_content_addressed(&png)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size =
        i64::try_from(size).map_err(|_| PdmError::Validation("thumbnail too large".into()))?;
    Ok(Some((sha, size)))
}

/// A terminal preview failure: record the reason on the version so the portal
/// can show it, then complete the job (no retry — the file will not convert
/// on the next attempt).
async fn fatal_preview(
    pool: &PgPool,
    version_id: Uuid,
    failure: CliFailure,
) -> Result<Option<(String, i64)>, PdmError> {
    let msg = match failure {
        CliFailure::Fatal(m) | CliFailure::Transient(m) => m,
        CliFailure::Cancelled => "ended".into(),
    };
    if let Err(e) = pdm_db::store_thumbnail_error(pool, version_id, &msg).await {
        warn!(version = %version_id, error = %e, "recording the preview error failed");
    }
    info!(version = %version_id, error = %msg, "preview.render: no thumbnail recorded");
    Ok(None)
}

/// Export the committed blob as an OBJ mesh and store it as a content-addressed
/// blob; returns `(sha256, size, format)`.
///
/// The file's real extension decides how the CLI reaches geometry (the same
/// [`pdm_core::preview_plan`] the thumbnail uses):
/// - CAD files the CLI opens directly (designs, STEP/IGES, FreeCAD, Rhino,
///   Inventor, meshes) export as-is through `file.export`;
/// - B-rep CAD the CLI reads only through a conversion (SolidWorks, CATIA, …)
///   — and anything whose direct export failed — is restated to STEP first,
///   then the STEP exports as a tessellated mesh;
/// - a file the CLI refuses both ways records the reason on the version
///   (`model_error`) and the job completes, so the portal shows why there is
///   no model instead of a silently-dead job;
/// - non-CAD files (documents, images, …) keep a clean "no model" state.
///
/// `Ok(None)` without an error is the skipped case: the CLI is not configured,
/// or the file type is not a CAD one.
async fn export_model(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<Option<(String, i64, String)>, PdmError> {
    let version_id = version_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing version_id in job payload".into()))?;

    let Some(cli) = cfg.solve_cli.as_deref() else {
        debug!(version = %version_id, "preview.model skipped: solvecraft-cli not configured");
        return Ok(None);
    };
    if !cad_cli_tool_enabled(pool).await {
        debug!(
            version = %version_id,
            "preview.model skipped: SolidCraft CLI is turned off in Settings › System"
        );
        return Ok(None);
    }

    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("version {version_id}")))?;
    let file = committed_file(pool, job).await?;
    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("blob for version".into()))?;

    let plan = if file.ext.is_empty() {
        pdm_core::PreviewPlan::Direct
    } else {
        pdm_core::preview_plan(&file.filename)
    };
    if matches!(plan, pdm_core::PreviewPlan::Skip) {
        debug!(version = %version_id, filename = %file.filename, "preview.model: not a CAD file the CLI opens; no model recorded");
        return Ok(None);
    }

    let data = store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    // The real extension in the temp name: a `.step` written `.solvecraft`
    // would be misread as a design.
    let ext = if file.ext.is_empty() {
        "solvecraft"
    } else {
        file.ext.as_str()
    };
    let tmp_in = std::env::temp_dir().join(format!("pdm-job-{job_id}.{ext}", job_id = job.id));
    let out_obj = std::env::temp_dir().join(format!("pdm-job-{job_id}.obj", job_id = job.id));
    let tmp_step = converted_step_path(job.id);
    std::fs::write(&tmp_in, &data).map_err(|e| PdmError::Storage(e.to_string()))?;
    let _ = std::fs::remove_file(&out_obj);
    let _ = std::fs::remove_file(&tmp_step);

    let obj = match cli_export(cli, &tmp_in, &out_obj, cfg.cpu_cores, cancel).await {
        Ok(obj) => obj,
        Err(CliFailure::Fatal(direct_err)) => {
            // The CLI could not open the file as-is: for the B-rep CAD formats
            // it restates as STEP, try `convert` and export the STEP instead.
            // (For its own designs and meshes the fallback is not taken — the
            // direct error is what gets recorded.)
            let convertible = matches!(plan, pdm_core::PreviewPlan::Convert)
                || pdm_core::CAD_CONVERT_EXTS.contains(&ext);
            if !convertible {
                let _ = std::fs::remove_file(&tmp_in);
                let _ = std::fs::remove_file(&out_obj);
                return fatal_model(pool, version_id, CliFailure::Fatal(direct_err)).await;
            }
            let via_step = match cli_convert(cli, &tmp_in, &tmp_step, cfg.cpu_cores, cancel).await {
                Ok(()) => cli_export(cli, &tmp_step, &out_obj, cfg.cpu_cores, cancel).await,
                Err(CliFailure::Fatal(convert_err)) => Err(CliFailure::Fatal(format!(
                    "the CLI could not open or convert this .{ext} file — {convert_err} (exporting it directly: {direct_err})"
                ))),
                Err(e) => Err(e),
            };
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&tmp_step);
            match via_step {
                Ok(obj) => {
                    let _ = std::fs::remove_file(&out_obj);
                    obj
                }
                Err(CliFailure::Cancelled) => {
                    let _ = std::fs::remove_file(&out_obj);
                    return Err(PdmError::Cancelled);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out_obj);
                    return fatal_model(pool, version_id, e).await;
                }
            }
        }
        Err(CliFailure::Cancelled) => {
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&out_obj);
            let _ = std::fs::remove_file(&tmp_step);
            return Err(PdmError::Cancelled);
        }
        Err(CliFailure::Transient(e)) => {
            let _ = std::fs::remove_file(&tmp_in);
            let _ = std::fs::remove_file(&out_obj);
            let _ = std::fs::remove_file(&tmp_step);
            return Err(PdmError::Internal(e));
        }
    };
    let _ = std::fs::remove_file(&tmp_in);
    let _ = std::fs::remove_file(&out_obj);
    let _ = std::fs::remove_file(&tmp_step);

    let (sha, size) = store
        .put_content_addressed(&obj)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size =
        i64::try_from(size).map_err(|_| PdmError::Validation("model too large".into()))?;
    Ok(Some((sha, size, "obj".into())))
}

/// A terminal model-export failure: record the reason on the version so the
/// portal can show it, then complete the job (no retry — the file will not
/// export on the next attempt).
async fn fatal_model(
    pool: &PgPool,
    version_id: Uuid,
    failure: CliFailure,
) -> Result<Option<(String, i64, String)>, PdmError> {
    let msg = match failure {
        CliFailure::Fatal(m) | CliFailure::Transient(m) => m,
        CliFailure::Cancelled => "ended".into(),
    };
    if let Err(e) = pdm_db::store_model_error(pool, version_id, &msg).await {
        warn!(version = %version_id, error = %e, "recording the model error failed");
    }
    info!(version = %version_id, error = %msg, "preview.model: no model recorded");
    Ok(None)
}

/// Run `solvecraft-cli convert` on the committed blob when its file is in a format the
/// converter reads (Inventor, FreeCAD, Rhino, STEP, IGES): the restated STEP is stored as a
/// content-addressed blob and recorded on the version. Returns `Ok(None)` when the CLI is not
/// configured or the file type is not convertible — the job is marked done (skipped).
async fn convert_cad(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<Option<(String, i64)>, PdmError> {
    let version_id = version_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing version_id in job payload".into()))?;
    let _item_id = item_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing item_id in job payload".into()))?;
    // An explicit regeneration must not end "done" without producing anything:
    // with the CLI missing or turned off, fail the job with the reason instead
    // of skipping it.
    let require_cli = job.payload.get("require_cli").and_then(|v| v.as_bool()) == Some(true);

    let Some(cli) = cfg.solve_cli.as_deref() else {
        if require_cli {
            return Err(PdmError::BadRequest("SolidCraft CLI is not configured".into()));
        }
        debug!(version = %version_id, "cad.convert skipped: solvecraft-cli not configured");
        return Ok(None);
    };
    if !cad_cli_tool_enabled(pool).await {
        if require_cli {
            return Err(PdmError::BadRequest(
                "SolidCraft CLI is turned off in Settings › System".into(),
            ));
        }
        debug!(
            version = %version_id,
            "cad.convert skipped: SolidCraft CLI is turned off in Settings › System"
        );
        return Ok(None);
    }

    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("version {version_id}")))?;
    let file = committed_file(pool, job).await?;
    let ext = file.ext;
    if !pdm_core::CAD_CONVERT_EXTS.contains(&ext.as_str()) {
        debug!(version = %version_id, ext = %ext, "cad.convert skipped: not a convertible extension");
        return Ok(None);
    }

    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("blob for version".into()))?;
    let data = store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    let tmp_in = std::env::temp_dir().join(format!("pdm-job-{}.{}", job.id, ext));
    let tmp_out = converted_step_path(job.id);
    std::fs::write(&tmp_in, &data).map_err(|e| PdmError::Storage(e.to_string()))?;
    let _ = std::fs::remove_file(&tmp_out);

    let res = cli_convert(cli, &tmp_in, &tmp_out, cfg.cpu_cores, cancel).await;
    let _ = std::fs::remove_file(&tmp_in);

    if let Err(failure) = res {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(match failure {
            CliFailure::Fatal(e) | CliFailure::Transient(e) => {
                PdmError::Internal(format!("solvecraft-cli convert failed: {e}"))
            }
            CliFailure::Cancelled => PdmError::Cancelled,
        });
    }

    let step = std::fs::read(&tmp_out).map_err(|e| PdmError::Storage(e.to_string()))?;
    let _ = std::fs::remove_file(&tmp_out);
    if step.is_empty() {
        return Err(PdmError::Internal(
            "solvecraft-cli convert wrote an empty STEP".into(),
        ));
    }

    let (sha, size) = store
        .put_content_addressed_repairing(&step)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size =
        i64::try_from(size).map_err(|_| PdmError::Validation("converted STEP too large".into()))?;
    Ok(Some((sha, size)))
}

/// Save a native artifact alongside its source; never change the committed head.
///
/// The file's format picks the converter ([`pdm_core::sc_converter`]): Dutchman
/// decodes the native CAD formats into a design with editable feature history
/// where it maps (pulling the newest GitHub release on demand when its binary
/// is missing); the SolidCraft CLI restates the remainder (meshes, IGES) as
/// geometry only.
async fn convert_to_solidcraft(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let version_id = version_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing version_id".into()))?;
    let source = pdm_db::version_source(pool, job.org_id, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("source version".into()))?;
    let file = committed_file(pool, job).await?;
    let router = job.payload.get("router").and_then(|v| v.as_bool()) == Some(true);
    let converter = if router && matches!(file.ext.as_str(), "step" | "stp") {
        Some(pdm_core::ScConverter::SolidcraftCli)
    } else {
        pdm_core::sc_converter(&file.filename)
    };
    let Some(converter) = converter else {
        return Err(PdmError::Validation(
            "file type is not supported for SolidCraft conversion".into(),
        ));
    };
    let version = pdm_db::get_version(pool, version_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("source version".into()))?;
    let blob = pdm_db::get_blob_by_id(pool, version.blob_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("source blob".into()))?;
    let work = tempfile::Builder::new()
        .prefix("pdm-native-")
        .tempdir()
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let input = work
        .path()
        .join(pdm_core::solidcraft_artifact_filename(
            &source.filename,
            source.seq,
        ))
        .with_extension(&file.ext);
    let output = work.path().join("converted.sc");
    store
        .download_by_sha(&blob.sha256, &input)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;

    let settings = pdm_db::get_dutchman_settings(pool, job.org_id).await?;
    match converter {
        pdm_core::ScConverter::Dutchman => {
            let dutchman = cfg
                .dutchman_cli
                .clone()
                .unwrap_or_else(pdm_update::dutchman_cli_path);
            // The server's settings name the release repo and version; a tool
            // turned off in Settings › System refuses the conversion.
            let tool = pdm_db::host_tool_setting(pool, pdm_db::ToolKey::Dutchman).await?;
            if !tool.enabled {
                return Err(PdmError::BadRequest(
                    "Dutchman is turned off in Settings › System — the conversion needs it"
                        .into(),
                ));
            }
            let repo = pdm_update::repo_in_effect(
                std::env::var(pdm_update::DUTCHMAN_REPO_ENV).ok().as_deref(),
                &tool.repo,
                pdm_update::DUTCHMAN_GITHUB,
            );
            let channel = pdm_update::version_in_effect(
                std::env::var(pdm_update::DUTCHMAN_CHANNEL_ENV).ok().as_deref(),
                &tool.version,
            );
            // No binary, or the wrong release: pull what the settings reference
            // before converting. Pulling is off when PDM_DUTCHMAN_UPDATE=0
            // (that keeps the fallback below).
            let updates_enabled = !pdm_update::dutchman_update_disabled();
            let _ = pdm_db::set_job_progress(pool, job.id, 20, "Checking Dutchman release").await;
            if updates_enabled {
                match pdm_update::ensure_dutchman_for_repo(
                    std::path::Path::new(&dutchman),
                    &repo,
                    &channel,
                )
                .await
                {
                    Ok(Some(tag)) => {
                        info!(channel = %channel, tag = %tag, "pulled the referenced Dutchman release for conversion");
                    }
                    Ok(None) => {}
                    Err(e) => debug!(%e, "Dutchman release pull failed"),
                }
            }
            if std::path::Path::new(&dutchman).exists() {
                if cancel.is_set() {
                    return Err(PdmError::Cancelled);
                }
                let _ = pdm_db::set_job_progress(pool, job.id, 30, "Decoding with Dutchman").await;
                // History verification runs the SolidCraft CLI: only while
                // that tool is on (Settings › System).
                let verify_cli = if settings.verify && cad_cli_tool_enabled(pool).await {
                    cfg.solve_cli.as_deref()
                } else {
                    None
                };
                run_dutchman(cfg, &dutchman, &input, &output, &settings, verify_cli, cancel)
                    .await?;
            } else if let Some(cli) = cfg.solve_cli.as_deref()
                && cad_cli_tool_enabled(pool).await
                && pdm_core::CAD_CONVERT_EXTS.contains(&file.ext.as_str())
            {
                warn!(
                    ext = %file.ext,
                    "Dutchman is not installed; restating this .{} through the SolidCraft CLI instead (no feature history)",
                    file.ext
                );
                run_solidcraft_cli(cli, &input, &output, cfg.cpu_cores, cancel).await?;
            } else {
                return Err(PdmError::BadRequest(format!(
                    "Dutchman is not installed ({dutchman} is missing); set PDM_DUTCHMAN_CLI or keep PDM_DUTCHMAN_UPDATE enabled so the PDM pulls the latest release"
                )));
            }
        }
        pdm_core::ScConverter::SolidcraftCli => {
            let cli = cfg
                .solve_cli
                .as_deref()
                .ok_or_else(|| PdmError::BadRequest("SolidCraft CLI is not configured".into()))?;
            if !cad_cli_tool_enabled(pool).await {
                return Err(PdmError::BadRequest(
                    "SolidCraft CLI is turned off in Settings › System".into(),
                ));
            }
            run_solidcraft_cli(cli, &input, &output, cfg.cpu_cores, cancel).await?;
        }
    }

    let _ = pdm_db::set_job_progress(pool, job.id, 85, "Storing design").await;
    let size = tokio::fs::metadata(&output)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?
        .len();
    if size == 0 || size > 512 * 1024 * 1024 {
        return Err(PdmError::Validation(
            "converted design is empty or exceeds 512 MiB".into(),
        ));
    }
    let data = tokio::fs::read(output)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let (sha, size) = store
        .put_content_addressed(&data)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size = i64::try_from(size)
        .map_err(|_| PdmError::Validation("converted design is too large".into()))?;
    // Router conversions publish the design and queue its DXF together.
    pdm_db::store_solidcraft_artifact(pool, version_id, job, &sha, size, router.then_some(&source))
        .await
}

/// `dutchman convert <in> <out.sc> --preset <org setting> --quiet --json`: decodes
/// the native file into a SolidCraft design, keeping editable feature history where
/// it maps. History is checked in the PDM's SolidCraft CLI when one is configured
/// (`--solidcraft`) unless the org disabled verification (`--no-verify`). Dutchman's
/// exit code is 0 when the design was written, 1 when it was not.
async fn run_dutchman(
    cfg: &WorkerConfig,
    dutchman: &str,
    input: &std::path::Path,
    output: &std::path::Path,
    settings: &pdm_core::DutchmanSettings,
    verify_cli: Option<&str>,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let mut command = tokio::process::Command::new(dutchman);
    apply_cpu_limit(&mut command, cfg.cpu_cores);
    command
        .kill_on_drop(true)
        .arg("convert")
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--preset")
        .arg(settings.preset.as_str())
        .arg("--quiet")
        .arg("--json");
    if settings.part_positions != "smart" {
        command
            .arg("--part-positions")
            .arg(settings.part_positions.as_str());
    }
    if settings.verify {
        if let Some(cli) = verify_cli {
            command.arg("--solidcraft").arg(cli);
        }
    } else {
        command.arg("--no-verify");
    }
    let result = match run_process(&mut command, Some(dutchman_budget(cfg, settings)), cancel).await
    {
        Ok(ProcessRun::Output(result)) => result,
        Ok(ProcessRun::TimedOut) => {
            return Err(PdmError::Internal(format!(
                "Dutchman conversion timed out after {} s",
                cfg.dutchman_timeout.as_secs()
            )));
        }
        Err(PdmError::Cancelled) => return Err(PdmError::Cancelled),
        Err(e) => return Err(PdmError::Internal(format!("running Dutchman: {e}"))),
    };
    if !result.status.success() {
        return Err(PdmError::Validation(format!(
            "Dutchman conversion failed: {}",
            cli_error_line(&result.stderr, &result.stdout)
        )));
    }
    // The `--json` final report (schema dutchman.convert/1) on stdout names what
    // carried across: log the history mode and how many features rebuilt.
    let report =
        serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&result.stdout));
    if let Ok(report) = report {
        let mode = report
            .get("mode")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown");
        let history = report.get("history");
        let rebuilt = history
            .and_then(|h| h.get("rebuilt"))
            .and_then(|v| v.as_u64());
        let needing = history
            .and_then(|h| h.get("needing"))
            .and_then(|v| v.as_u64());
        info!(mode, rebuilt, needing, "Dutchman conversion finished");
    }
    Ok(())
}

/// The wall-clock budget for a Dutchman run: the org's override when set, else
/// the worker default.
fn dutchman_budget(cfg: &WorkerConfig, settings: &pdm_core::DutchmanSettings) -> Duration {
    if settings.timeout_secs > 0 {
        Duration::from_secs(settings.timeout_secs)
    } else {
        cfg.dutchman_timeout
    }
}

/// `onshape.import`: fetch one Onshape Part Studio into the vault as a
/// `.onshape-bundle` version through `dutchman onshape fetch` (using the org's
/// Onshape API keys), then hand the conversion to the regular `cad.solidcraft`
/// job. The referenced Dutchman build must carry the Onshape reader
/// (nightly / onshape-preview channels).
async fn onshape_import(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let url = job
        .payload
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PdmError::Validation("missing url in job payload".into()))?;
    let item_id = item_id_from_job(job)
        .ok_or_else(|| PdmError::Validation("missing item_id in job payload".into()))?;
    let author_id = job
        .payload
        .get("author_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| PdmError::Validation("missing author_id in job payload".into()))?;

    let item = pdm_db::get_item(pool, item_id, job.org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))?;
    let settings = pdm_db::get_dutchman_settings(pool, job.org_id).await?;

    let dutchman = cfg
        .dutchman_cli
        .clone()
        .unwrap_or_else(pdm_update::dutchman_cli_path);
    // The server's settings name the release repo and version; a tool turned
    // off in Settings › System refuses the import.
    let tool = pdm_db::host_tool_setting(pool, pdm_db::ToolKey::Dutchman).await?;
    if !tool.enabled {
        return Err(PdmError::BadRequest(
            "Dutchman is turned off in Settings › System — the Onshape bundle import needs it"
                .into(),
        ));
    }
    let repo = pdm_update::repo_in_effect(
        std::env::var(pdm_update::DUTCHMAN_REPO_ENV).ok().as_deref(),
        &tool.repo,
        pdm_update::DUTCHMAN_GITHUB,
    );
    let channel = pdm_update::version_in_effect(
        std::env::var(pdm_update::DUTCHMAN_CHANNEL_ENV).ok().as_deref(),
        &tool.version,
    );
    let updates_enabled = !pdm_update::dutchman_update_disabled();
    if updates_enabled {
        match pdm_update::ensure_dutchman_for_repo(std::path::Path::new(&dutchman), &repo, &channel).await
        {
            Ok(Some(tag)) => {
                info!(channel = %channel, tag = %tag, "pulled the referenced Dutchman release for the Onshape import");
            }
            Ok(None) => {}
            Err(e) => {
                return Err(PdmError::Internal(format!(
                    "pulling Dutchman for {channel} failed: {e}",
                )));
            }
        }
    }
    if !std::path::Path::new(&dutchman).exists() {
        return Err(PdmError::BadRequest(
            "Dutchman is not installed and updates are disabled (PDM_DUTCHMAN_UPDATE=0)".into(),
        ));
    }

    // The org's Onshape keys, handed to dutchman as environment variables —
    // the documented script path (ONSHAPE_ACCESS_KEY / ONSHAPE_SECRET_KEY).
    let onshape = pdm_db::get_onshape_settings(pool, job.org_id).await?;
    let access_key = onshape
        .get("access_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let secret_key = onshape.get("secret").and_then(|v| v.as_str()).unwrap_or("");
    if access_key.is_empty() || secret_key.is_empty() {
        return Err(PdmError::BadRequest(
            "Onshape API keys are not configured — set them in Settings".into(),
        ));
    }

    let work = tempfile::Builder::new()
        .prefix("pdm-onshape-")
        .tempdir()
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let bundle = work.path().join("import.onshape-bundle");
    let max_calls = settings.onshape_call_budget().to_string();
    let mut fetch = limited_command(&dutchman, cfg.cpu_cores);
    let result = match run_process(
        fetch
            .kill_on_drop(true)
            .env("ONSHAPE_ACCESS_KEY", access_key)
            .env("ONSHAPE_SECRET_KEY", secret_key)
            .arg("onshape")
            .arg("fetch")
            .arg(url)
            .arg("--out")
            .arg(&bundle)
            .arg("--max-calls")
            .arg(&max_calls)
            .arg("--quiet")
            .arg("--json"),
        Some(dutchman_budget(cfg, &settings)),
        cancel,
    )
    .await
    {
        Ok(ProcessRun::Output(result)) => result,
        Ok(ProcessRun::TimedOut) => {
            return Err(PdmError::Internal(format!(
                "Onshape fetch timed out after {} s",
                dutchman_budget(cfg, &settings).as_secs()
            )));
        }
        Err(PdmError::Cancelled) => return Err(PdmError::Cancelled),
        Err(e) => {
            return Err(PdmError::Internal(format!(
                "running Dutchman onshape fetch: {e}"
            )));
        }
    };
    if !result.status.success() {
        if String::from_utf8_lossy(&result.stderr).contains("unrecognized subcommand 'onshape'") {
            return Err(PdmError::Validation(format!(
                "The installed Dutchman build on channel '{}' has no Onshape reader. Select and update an Onshape-capable release (for example onshape-preview-2) in System → Dutchman, then retry. Alternatively, upload an exported STEP through the project's Manual STEP fallback.",
                settings.channel
            )));
        }
        let report_err =
            serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&result.stdout))
                .ok()
                .and_then(|r| {
                    r.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .map(str::to_string)
                });
        return Err(PdmError::Validation(format!(
            "Onshape fetch failed: {}",
            report_err.unwrap_or_else(|| cli_error_line(&result.stderr, &result.stdout))
        )));
    }
    // The fetch report (schema dutchman.onshape-fetch/1) names what went wrong when ok=false.
    if let Ok(report) =
        serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&result.stdout))
        && report.get("ok").and_then(|v| v.as_bool()) == Some(false)
    {
        let message = report
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("the fetch reported a failure");
        return Err(PdmError::Validation(format!(
            "Onshape fetch failed: {message}"
        )));
    }

    // Match the maximum compressed input size supported by Dutchman.
    const MAX_BUNDLE_BYTES: u64 = 1 << 30;
    let size = tokio::fs::metadata(&bundle)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?
        .len();
    if size == 0 || size > MAX_BUNDLE_BYTES {
        return Err(PdmError::Validation(
            "Onshape bundle is empty or exceeds 1 GiB".into(),
        ));
    }

    let (sha, size) = store
        .put_file_content_addressed(&bundle)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let size =
        i64::try_from(size).map_err(|_| PdmError::Validation("Onshape bundle too large".into()))?;
    let blob = pdm_db::upload_blob(pool, job.org_id, &sha, size, &sha).await?;
    let filename = format!("{}.onshape-bundle", item.part_number);
    let file = pdm_db::ensure_file(pool, item_id, &filename, "application/zip").await?;
    let head = pdm_db::get_head_version(pool, file.id).await?;
    let version = pdm_db::create_version(
        pool,
        file.id,
        blob.id,
        author_id,
        &format!("Imported from Onshape {url}"),
        head.as_ref().map(|h| h.id),
        "onshape-bundle",
        false,
    )
    .await?;

    // The usual follow-ups: measurements/preview (a clean skip), the 3D model
    // export and the SolidCraft conversion the import exists for.
    // queue_solidcraft_conversion records the job id on the version so the
    // artifact store cannot be superseded by a stale claim.
    let follow_up =
        serde_json::json!({ "version_id": version.id, "item_id": item_id, "filename": filename });
    let _ = pdm_db::enqueue_job(pool, job.org_id, "design.analyze", &follow_up).await;
    let _ = pdm_db::enqueue_job(pool, job.org_id, "preview.render", &follow_up).await;
    let _ = pdm_db::enqueue_job(pool, job.org_id, "preview.model", &follow_up).await;
    let source = pdm_db::VersionSource {
        item_id: item.id,
        filename: filename.clone(),
        seq: version.seq,
        native_format: "onshape-bundle".into(),
    };
    pdm_db::queue_solidcraft_conversion(pool, job.org_id, version.id, &source).await?;
    info!(item = %item_id, version = %version.id, "Onshape import checked in as a bundle version");
    Ok(())
}

/// `solidcraft-cli run <in> --save <out> --quiet`: restates a file the Dutchman
/// release does not decode (meshes, IGES) into a native design, geometry only.
async fn run_solidcraft_cli(
    cli: &str,
    input: &std::path::Path,
    output: &std::path::Path,
    cpu_cores: u32,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let mut run = limited_command(cli, cpu_cores);
    let result = match run_process(
        run.kill_on_drop(true)
            .arg("run")
            .arg(input)
            .arg("--save")
            .arg(output)
            .arg("--quiet"),
        Some(Duration::from_secs(120)),
        cancel,
    )
    .await
    {
        Ok(ProcessRun::Output(result)) => result,
        Ok(ProcessRun::TimedOut) => {
            return Err(PdmError::Internal("SolidCraft conversion timed out".into()));
        }
        Err(PdmError::Cancelled) => return Err(PdmError::Cancelled),
        Err(e) => {
            return Err(PdmError::Internal(format!(
                "running SolidCraft conversion: {e}"
            )));
        }
    };
    if !result.status.success() {
        return Err(PdmError::Validation(format!(
            "SolidCraft conversion failed: {}",
            cli_error_line(&result.stderr, &result.stdout)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    #[test]
    fn router_layers_on_follows_env_or_org_setting() {
        let on = pdm_core::NestDefaults {
            router_layers: Some(true),
            ..Default::default()
        };
        let off = pdm_core::NestDefaults {
            router_layers: Some(false),
            ..Default::default()
        };
        let unset = pdm_core::NestDefaults::default();
        assert!(router_layers_on(true, None));
        assert!(router_layers_on(true, Some(&off)));
        assert!(router_layers_on(false, Some(&on)));
        assert!(!router_layers_on(false, None));
        assert!(!router_layers_on(false, Some(&unset)));
        assert!(!router_layers_on(false, Some(&off)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn product_admission_failure_retries_coarse_viewport() {
        use std::os::unix::fs::PermissionsExt;
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        let script = dir.path().join("fake-cli");
        let script_bytes = r##"#!/bin/sh
if [ "$1" = render ]; then
  printf '%s\n' 'error: LimitExceeded: product image exceeds its triangle/appearance/polyline admission cap' >&2
  exit 1
fi
[ "$1" = snapshot ] || exit 2
case " $* " in *" --quality coarse "*) ;; *) exit 3 ;; esac
while [ "$#" -gt 0 ]; do
  if [ "$1" = --out ]; then shift; printf 'preview' > "$1"; exit 0; fi
  shift
done
exit 4
"##;
        let Ok(()) = std::fs::write(&script, script_bytes).and_then(|_| {
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        }) else {
            return;
        };
        let Some(cli) = script.to_str() else {
            return;
        };
        // The sender must outlive the run: a gone sender reads as an end request.
        let (_keep, mut cancel) = cancel_idle();
        let Ok(png) = cli_snapshot(
            cli,
            &dir.path().join("model.step"),
            &dir.path().join("preview.png"),
            "auto",
            "transparent",
            0,
            &mut cancel,
        )
        .await
        else {
            return;
        };
        assert_eq!(png, b"preview");
    }

    /// `run_process` kills the child promptly when the end request arrives.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_process_kills_the_child_when_cancelled() {
        let (tx, rx) = watch::channel(false);
        let mut cancel = Cancel {
            rx,
            flag: Arc::new(AtomicBool::new(false)),
        };
        // A process that would run for a long time; killing it must end the
        // wait well before any budget or sleep elapses.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("sleep 30").kill_on_drop(true);
        let started = tokio::time::Instant::now();
        let flipper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(true);
        });
        let out = tokio::join!(
            flipper,
            run_process(&mut cmd, Some(Duration::from_secs(120)), &mut cancel)
        );
        assert!(
            matches!(out.1, Err(PdmError::Cancelled)),
            "expected Cancelled, got {:#?}",
            out.1
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "kill was not prompt"
        );
    }

    /// `run_process` returns what the child writes to stdout and stderr, as
    /// `Command::output()` did. A job reads its CLI answer from there
    /// (`design.analyze` parses the JSON of `eval` on stdout). The child gets no
    /// stdin, so a read from stdin ends at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_process_returns_the_child_output() {
        let (_tx, rx) = watch::channel(false);
        let mut cancel = Cancel {
            rx,
            flag: Arc::new(AtomicBool::new(false)),
        };
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("cat; printf '{\"ok\":true}'; printf 'a warning' >&2")
            .kill_on_drop(true);
        let out = run_process(&mut cmd, Some(Duration::from_secs(20)), &mut cancel).await;
        assert!(
            matches!(out, Ok(ProcessRun::Output(_))),
            "expected the child's output, got {out:#?}"
        );
        let Ok(ProcessRun::Output(out)) = out else {
            return;
        };
        assert!(out.status.success());
        assert_eq!(out.stdout, b"{\"ok\":true}");
        assert_eq!(out.stderr, b"a warning");
    }

    fn job_with(kind: &str, payload: serde_json::Value) -> Job {
        Job {
            id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            kind: kind.to_string(),
            payload,
            status: "queued".to_string(),
            attempts: 0,
            max_attempts: 3,
            last_error: String::new(),
            created_at: chrono::Utc::now(),
            progress: None,
            progress_note: String::new(),
            cancel_requested: false,
            runner: "server".to_string(),
            pool: String::new(),
            lease_until: None,
            requested_by: None,
            claimed_by: None,
            result: None,
        }
    }

    /// A job with no pending end request.
    fn cancel_unrequested() -> Cancel {
        let (_tx, rx) = watch::channel(false);
        Cancel {
            rx,
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A job with no pending end request, with the sender kept alive by the
    /// caller. `cancel_unrequested` drops its sender at once, and a watch
    /// receiver whose sender is gone resolves `changed()` immediately — which
    /// `run_process`' race then reads as an end request. Tests that run a
    /// process must hold the sender for the job's duration, as `run_job` does.
    fn cancel_idle() -> (watch::Sender<bool>, Cancel) {
        let (tx, rx) = watch::channel(false);
        (
            tx,
            Cancel {
                rx,
                flag: Arc::new(AtomicBool::new(false)),
            },
        )
    }

    /// The sparrow arguments of one try with a 60 s limit, in one line.
    fn sparrow_line(extra_try: u32, seed: Option<i64>, workers: u32) -> String {
        sparrow_args(std::path::Path::new("inst.json"), extra_try, seed, 60, workers)
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_first_try_of_sparrow_uses_the_seed_and_the_full_limit() {
        assert_eq!(
            sparrow_line(0, Some(7), 4),
            "-i inst.json -t 60 -s 7 --workers 4"
        );
        assert_eq!(sparrow_line(0, None, 0), "-i inst.json -t 60");
    }

    #[test]
    fn an_extra_try_of_sparrow_uses_another_seed_and_the_early_stop() {
        assert_eq!(
            sparrow_line(2, Some(7), 4),
            "-i inst.json -t 60 -s 9 --workers 4 -x"
        );
        assert_eq!(sparrow_line(1, None, 0), "-i inst.json -t 60 -x");
        // The seed after the largest one is not a negative number.
        assert_eq!(
            sparrow_line(1, Some(i64::MAX), 0),
            "-i inst.json -t 60 -s 1 -x"
        );
    }

    fn cfg_with_cli(cli: Option<&str>) -> WorkerConfig {
        WorkerConfig {
            poll_interval: Duration::from_millis(1),
            batch_size: 1,
            concurrency: 1,
            cpu_cores: 0,
            solve_cli: cli.map(str::to_string),
            dutchman_cli: None,
            dutchman_timeout: Duration::from_secs(120),
            drawing_pdf_timeout: Duration::from_secs(300),
            sparrow_cli: None,
            router_layers: false,
            name: "test-worker".to_string(),
            kinds: None,
            nest_extra_tries: 2,
        }
    }

    /// A lazy pool that never connects: enough for job kinds that skip
    /// before touching the database.
    fn lazy_pool() -> Option<PgPool> {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://pdm:pdm@localhost:5432/pdm-worker-test")
            .ok()
    }

    async fn local_store() -> Option<Arc<BlobStore>> {
        let dir = std::env::temp_dir().join(format!("pdm-worker-test-{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&dir);
        pdm_storage::BlobStore::create(&pdm_storage::Backend::Local(dir))
            .await
            .ok()
            .map(Arc::new)
    }

    #[tokio::test]
    async fn unknown_job_kind_is_done() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with("totally.unknown", serde_json::json!({}));
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Ok(Outcome::Done)));
    }

    #[tokio::test]
    async fn preview_render_without_cli_skips() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with(
            "preview.render",
            serde_json::json!({ "version_id": Uuid::new_v4().to_string() }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Ok(Outcome::Done)));
    }

    #[tokio::test]
    async fn preview_render_missing_version_id_fails_validation() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with("preview.render", serde_json::json!({}));
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Err(PdmError::Validation(_))));
    }

    #[tokio::test]
    async fn cad_convert_without_cli_skips() {
        // `convert_cad` resolves the ids, then skips before the CLI check — but both ids must
        // be present for the job to be actionable.
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with(
            "cad.convert",
            serde_json::json!({
                "version_id": Uuid::new_v4().to_string(),
                "item_id": Uuid::new_v4().to_string(),
            }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Ok(Outcome::Done)));
    }

    #[tokio::test]
    async fn cad_convert_missing_item_id_fails_validation() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with(
            "cad.convert",
            serde_json::json!({ "version_id": Uuid::new_v4().to_string() }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Err(PdmError::Validation(_))));
    }

    #[test]
    fn step_output_cleanup_preserves_the_committed_input() -> Result<(), std::io::Error> {
        let job_id = Uuid::new_v4();
        let input = std::env::temp_dir().join(format!("pdm-job-{job_id}.step"));
        let output = converted_step_path(job_id);
        let source = b"ISO-10303-21; committed STEP bytes";
        std::fs::write(&input, source)?;
        std::fs::write(&output, b"stale conversion output")?;
        std::fs::remove_file(&output)?;
        let preserved = std::fs::read(&input);
        let _ = std::fs::remove_file(&input);
        assert_eq!(preserved?, source);
        Ok(())
    }

    #[test]
    fn cli_error_line_takes_the_first_nonempty_line_capped() {
        let stderr = b"error: /tmp/x.sldprt: not a supported format\nsecond line\nthird line\n";
        assert_eq!(
            cli_error_line(stderr, b""),
            "error: /tmp/x.sldprt: not a supported format"
        );
        let long = format!("error: {}", "x".repeat(500));
        assert_eq!(
            cli_error_line(long.as_bytes(), b""),
            format!("error: {}", "x".repeat(293))
        );
        assert_eq!(cli_error_line(b"  \n", b"fallback line\n"), "fallback line");
        assert_eq!(cli_error_line(b"", b""), "the CLI gave no error output");
    }

    #[tokio::test]
    async fn committed_file_without_item_id_is_legacy() -> Result<(), PdmError> {
        let Some(pool) = lazy_pool() else {
            return Ok(());
        };
        let job = job_with(
            "preview.render",
            serde_json::json!({ "version_id": Uuid::new_v4().to_string() }),
        );
        let file = committed_file(&pool, &job).await?;
        assert!(file.filename.is_empty() && file.ext.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn design_analyze_without_cli_skips_to_measurements() {
        // `analyze_design` resolves the version/blob before the CLI check, so this
        // needs a live DB (PDM_TEST_DATABASE_URL); skipped otherwise.
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping design.analyze skip test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let stamp = Uuid::new_v4().to_string();
        let org = match pdm_db::create_org(&pool, &format!("worker-test-{stamp}")).await {
            Ok(o) => o,
            Err(_) => return,
        };
        let user = match pdm_db::create_user(
            &pool,
            org.id,
            &format!("w-{stamp}@test.dev"),
            "Worker Test",
            "editor",
            None,
        )
        .await
        {
            Ok(u) => u,
            Err(_) => return,
        };
        let project = match pdm_db::create_project(
            &pool,
            org.id,
            &format!("worker-proj-{stamp}"),
            "",
        )
        .await
        {
            Ok(p) => p,
            Err(_) => return,
        };
        let item = match pdm_db::create_item(
            &pool,
            org.id,
            project.id,
            None,
            &format!("BE-WKR-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        {
            Ok(i) => i,
            Err(_) => return,
        };
        let file =
            match pdm_db::ensure_file(&pool, item.id, "w.solvecraft", "application/octet-stream")
                .await
            {
                Ok(f) => f,
                Err(_) => return,
            };
        let blob = match pdm_db::upload_blob(
            &pool,
            org.id,
            "3333333333333333333333333333333333333333333333333333333333333333",
            1,
            "3333333333333333333333333333333333333333333333333333333333333333",
        )
        .await
        {
            Ok(b) => b,
            Err(_) => return,
        };
        let version = match pdm_db::create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "worker test",
            None,
            "",
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };

        let store = local_store().await;
        let Some(store) = store else { return };
        let job = job_with(
            "design.analyze",
            serde_json::json!({ "version_id": version.id.to_string() }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(
            matches!(&outcome, Ok(Outcome::Measurements(m)) if m.get("skipped").and_then(|v| v.as_bool()) == Some(true)),
            "design.analyze without CLI should skip: {outcome:?}"
        );
    }

    /// A `cad.solidcraft` job on a `.f3d` (a Dutchman-only format) converts
    /// through the Dutchman binary and stores the design it wrote. Needs a
    /// live DB (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn cad_solidcraft_converts_through_dutchman() {
        use std::os::unix::fs::PermissionsExt;
        // The fake binary must win: no release pulls from GitHub in this test.
        unsafe { std::env::set_var("PDM_DUTCHMAN_UPDATE", "0") };
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the Dutchman conversion test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let stamp = Uuid::new_v4().to_string();
        let org = match pdm_db::create_org(&pool, &format!("dutchman-test-{stamp}")).await {
            Ok(o) => o,
            Err(_) => return,
        };
        let user = match pdm_db::create_user(
            &pool,
            org.id,
            &format!("d-{stamp}@test.dev"),
            "Dutchman Test",
            "editor",
            None,
        )
        .await
        {
            Ok(u) => u,
            Err(_) => return,
        };
        let project = match pdm_db::create_project(
            &pool,
            org.id,
            &format!("dutchman-proj-{stamp}"),
            "",
        )
        .await
        {
            Ok(p) => p,
            Err(_) => return,
        };
        let item = match pdm_db::create_item(
            &pool,
            org.id,
            project.id,
            None,
            &format!("BE-DNM-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        {
            Ok(i) => i,
            Err(_) => return,
        };
        let file =
            match pdm_db::ensure_file(&pool, item.id, "bracket.f3d", "application/octet-stream")
                .await
            {
                Ok(f) => f,
                Err(_) => return,
            };
        let store = local_store().await;
        let Some(store) = store else { return };
        let source = b"f3d-bytes".to_vec();
        let (sha, size) = match store.put_content_addressed(&source).await {
            Ok(v) => v,
            Err(_) => return,
        };
        let blob =
            match pdm_db::upload_blob(&pool, org.id, &sha, i64::try_from(size).unwrap_or(1), &sha)
                .await
            {
                Ok(b) => b,
                Err(_) => return,
            };
        let version = match pdm_db::create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "dutchman test",
            None,
            "",
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };

        // A stand-in dutchman: writes the design named by -o and prints the
        // report line the worker logs.
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        let fake = dir.path().join("dutchman");
        let written = std::fs::write(
            &fake,
            r##"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o|--out) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[ -n "$out" ] || exit 2
printf 'sc-bytes' > "$out"
printf '{"ok":true,"mode":"history","history":{"rebuilt":3,"needing":3}}\n'
"##,
        );
        let Ok(()) = written
            .and_then(|_| std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)))
        else {
            return;
        };
        let Some(dutchman_str) = fake.to_str() else {
            return;
        };

        let mut cfg = cfg_with_cli(None);
        cfg.dutchman_cli = Some(dutchman_str.to_string());
        // A real job row in the version's org: the worker resolves the source
        // scoped to the job's org (`version_source` filters on it), and it
        // writes the artifact only while the version points at this job.
        // Production creates the row and the link in
        // `queue_solidcraft_conversion`; mirror both here.
        let job = match pdm_db::enqueue_job(
            &pool,
            org.id,
            "cad.solidcraft",
            &serde_json::json!({
                "version_id": version.id,
                "item_id": item.id,
                "filename": "bracket.f3d"
            }),
        )
        .await
        {
            Ok(j) => j,
            Err(_) => return,
        };
        let linked = sqlx::query(
            "UPDATE file_versions SET derived_solidcraft_job_id = $2 WHERE id = $1",
        )
        .bind(version.id)
        .bind(job.id)
        .execute(&pool)
        .await;
        assert!(linked.is_ok(), "linking the version to the job: {linked:?}");
        // The sender must outlive the run: a gone sender reads as an end request.
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "cad.solidcraft through Dutchman should store the design: {outcome:?}"
        );
        let Ok(artifact) = pdm_db::get_solidcraft_artifact(&pool, version.id).await else {
            return;
        };
        let Ok((want, _)) = store.put_content_addressed(b"sc-bytes").await else {
            return;
        };
        assert_eq!(artifact.sha256.as_deref(), Some(want.as_str()));
        assert!(artifact.error.is_none(), "no error should be recorded");
    }

    #[tokio::test]
    async fn preview_model_without_cli_skips() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with(
            "preview.model",
            serde_json::json!({ "version_id": Uuid::new_v4().to_string() }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Ok(Outcome::Done)));
    }

    #[tokio::test]
    async fn preview_model_missing_version_id_fails_validation() {
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some(pool) = lazy_pool() else { return };
        let job = job_with("preview.model", serde_json::json!({}));
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(None),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(matches!(outcome, Err(PdmError::Validation(_))));
    }

    /// Build a version whose committed blob is `source`, for the model tests.
    async fn model_test_version(
        pool: &sqlx::postgres::PgPool,
        store: &Arc<BlobStore>,
        filename: &str,
        source: &[u8],
    ) -> Option<(Uuid, pdm_core::FileVersion)> {
        let stamp = Uuid::new_v4().to_string();
        let org = pdm_db::create_org(pool, &format!("model-test-{stamp}")).await.ok()?;
        let user = pdm_db::create_user(pool, org.id, &format!("m-{stamp}@test.dev"), "Model Test", "editor", None).await.ok()?;
        let project = pdm_db::create_project(pool, org.id, &format!("model-proj-{stamp}"), "").await.ok()?;
        let item = pdm_db::create_item(pool, org.id, project.id, None, &format!("BE-MDL-{stamp}"), "", "BE", Some(user.id)).await.ok()?;
        let file = pdm_db::ensure_file(pool, item.id, filename, "application/octet-stream").await.ok()?;
        let (sha, size) = store.put_content_addressed(source).await.ok()?;
        let blob = pdm_db::upload_blob(pool, org.id, &sha, i64::try_from(size).ok()?, &sha).await.ok()?;
        let version = pdm_db::create_version(pool, file.id, blob.id, user.id, "model test", None, "", false).await.ok()?;
        Some((item.id, version))
    }

    /// A stand-in `solvecraft-cli` whose `run` writes `payload` to the `--out`
    /// path; anything else exits nonzero.
    #[cfg(unix)]
    fn fake_export_cli(dir: &std::path::Path, payload: Option<&[u8]>) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("solvecraft-cli");
        let script = match payload {
            Some(bytes) => {
                let text = String::from_utf8(bytes.to_vec()).ok()?;
                format!(
                    "#!/bin/sh\n[ \"$1\" = run ] || exit 2\nout=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --out) out=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\n[ -n \"$out\" ] || exit 3\nprintf '%s' '{}' > \"$out\"\n",
                    text.replace('\'', "'\\''")
                )
            }
            None => "#!/bin/sh\necho 'error: unsupported format' >&2\nexit 1\n".to_string(),
        };
        std::fs::write(&fake, script).ok()?;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).ok()?;
        fake.to_str().map(str::to_string)
    }

    /// A `preview.model` job exports the committed blob through the CLI's
    /// `file.export` (`run --in --out model.obj`) and stores the OBJ as a
    /// content-addressed blob; the persist step records the SHA, size and
    /// format on the version. Needs a live DB (PDM_TEST_DATABASE_URL); skipped
    /// otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn preview_model_exports_obj_through_the_cli() {
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the model export test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some((item_id, version)) = model_test_version(&pool, &store, "bracket.step", b"ISO-10303-21; step bytes").await else {
            return;
        };
        let Ok(dir) = tempfile::tempdir() else { return };
        let obj = b"v 0 0 0\nv 10 0 0\nv 10 20 0\nv 0 20 0\nf 1 2 3 4\n";
        let Some(cli) = fake_export_cli(dir.path(), Some(obj)) else { return };
        let job = job_with(
            "preview.model",
            serde_json::json!({
                "version_id": version.id.to_string(),
                "item_id": item_id.to_string(),
                "filename": "bracket.step"
            }),
        );
        let (_keep_tx, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg_with_cli(Some(&cli)), &job, &mut cancel).await;
        assert!(
            matches!(outcome, Ok(Outcome::Model { .. })),
            "the export should produce a model: {outcome:?}"
        );
        let Ok(Outcome::Model { sha256, size_bytes, format }) = outcome else { return };
        let Ok((want_sha, want_size)) = store.put_content_addressed(obj).await else { return };
        assert_eq!(sha256, want_sha, "the OBJ is stored content-addressed");
        assert_eq!(size_bytes, i64::try_from(want_size).unwrap_or(-1));
        assert_eq!(format, "obj");
        // The persist step records the columns the portal reads.
        persist_model(&pool, &job, &sha256, size_bytes, &format).await.ok();
        let Ok(Some(stored)) = pdm_db::get_version(&pool, version.id).await else { return };
        assert_eq!(stored.model_sha256.as_deref(), Some(want_sha.as_str()));
        assert_eq!(stored.model_size_bytes, Some(size_bytes));
        assert_eq!(stored.model_format.as_deref(), Some("obj"));
        assert_eq!(stored.model_error, None, "a success clears any earlier error");
    }

    /// A file the CLI refuses records the reason on the version (`model_error`)
    /// and completes the job — no retry, no dead letter. Needs a live DB
    /// (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn preview_model_records_a_fatal_refusal() {
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the model refusal test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let store = local_store().await;
        let Some(store) = store else { return };
        // A design the CLI opens directly: no convert fallback, the refusal stands.
        let Some((item_id, version)) = model_test_version(&pool, &store, "part.sc", b"design bytes").await else {
            return;
        };
        let Ok(dir) = tempfile::tempdir() else { return };
        let Some(cli) = fake_export_cli(dir.path(), None) else { return };
        let job = job_with(
            "preview.model",
            serde_json::json!({
                "version_id": version.id.to_string(),
                "item_id": item_id.to_string(),
                "filename": "part.sc"
            }),
        );
        let (_keep_tx, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg_with_cli(Some(&cli)), &job, &mut cancel).await;
        assert!(
            matches!(outcome, Ok(Outcome::Done)),
            "a refusal completes the job: {outcome:?}"
        );
        let Ok(Some(stored)) = pdm_db::get_version(&pool, version.id).await else { return };
        let err = stored.model_error.unwrap_or_default();
        assert!(err.contains("unsupported"), "the reason is recorded on the version: {err:?}");
        assert_eq!(stored.model_sha256, None, "no model is recorded");
    }

    /// A non-CAD file keeps the clean "no model" state: the job completes with
    /// nothing recorded, even with a CLI configured. Needs a live DB
    /// (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[tokio::test]
    async fn preview_model_skips_non_cad_files() {
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the non-CAD skip test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let store = local_store().await;
        let Some(store) = store else { return };
        let Some((item_id, version)) = model_test_version(&pool, &store, "doc.pdf", b"%PDF-1.4").await else {
            return;
        };
        // A CLI that would fail loudly if it were ever run: the skip must beat it.
        let job = job_with(
            "preview.model",
            serde_json::json!({
                "version_id": version.id.to_string(),
                "item_id": item_id.to_string(),
                "filename": "doc.pdf"
            }),
        );
        let outcome = run_job_kind(
            &pool,
            &store,
            &cfg_with_cli(Some("/nonexistent/solvecraft-cli")),
            &job,
            &mut cancel_unrequested(),
        )
        .await;
        assert!(
            matches!(outcome, Ok(Outcome::Done)),
            "a non-CAD file skips cleanly: {outcome:?}"
        );
        let Ok(Some(stored)) = pdm_db::get_version(&pool, version.id).await else { return };
        assert_eq!(stored.model_sha256, None);
        assert_eq!(stored.model_error, None, "a skip records no error");
    }
    /// A router conversion chains the flat pattern: once the design is stored,
    /// the worker queues `sheet.flat-pattern` for that version with the router
    /// flag (which forces the router layers). A plain conversion does not
    /// chain. Needs a live DB (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn router_conversion_chains_a_flat_pattern_job() {
        use std::os::unix::fs::PermissionsExt;
        // The fake binary must win: no release pulls from GitHub in this test.
        unsafe { std::env::set_var("PDM_DUTCHMAN_UPDATE", "0") };
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the router chain test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let stamp = Uuid::new_v4().to_string();
        let org = match pdm_db::create_org(&pool, &format!("router-chain-{stamp}")).await {
            Ok(o) => o,
            Err(_) => return,
        };
        let user = match pdm_db::create_user(
            &pool,
            org.id,
            &format!("r-{stamp}@test.dev"),
            "Router Test",
            "editor",
            None,
        )
        .await
        {
            Ok(u) => u,
            Err(_) => return,
        };
        let project =
            match pdm_db::create_project(&pool, org.id, &format!("router-proj-{stamp}"), "").await
            {
                Ok(p) => p,
                Err(_) => return,
            };
        let item = match pdm_db::create_item(
            &pool,
            org.id,
            project.id,
            None,
            &format!("BE-RCH-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        {
            Ok(i) => i,
            Err(_) => return,
        };
        let file =
            match pdm_db::ensure_file(&pool, item.id, "panel.step", "application/step").await
            {
                Ok(f) => f,
                Err(_) => return,
            };
        let store = local_store().await;
        let Some(store) = store else { return };
        let source = b"step-bytes".to_vec();
        let (sha, size) = match store.put_content_addressed(&source).await {
            Ok(v) => v,
            Err(_) => return,
        };
        let blob = match pdm_db::upload_blob(
            &pool,
            org.id,
            &sha,
            i64::try_from(size).unwrap_or(1),
            &sha,
        )
        .await
        {
            Ok(b) => b,
            Err(_) => return,
        };
        let version = match pdm_db::create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "onshape chain test",
            None,
            "",
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };

        // A stand-in solidcraft-cli: `run <in> --save <out>` restates any
        // input into the design bytes the test knows.
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        let fake = dir.path().join("solidcraft-cli");
        let written = std::fs::write(
            &fake,
            r##"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --save) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[ -n "$out" ] || exit 2
printf 'restated-sc-bytes' > "$out"
"##,
        );
        let Ok(()) = written
            .and_then(|_| std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)))
        else {
            return;
        };
        let Some(cli) = fake.to_str() else {
            return;
        };

        let mut cfg = cfg_with_cli(Some(cli));
        // No Dutchman on this path: the STEP falls back to the SolidCraft CLI.
        cfg.dutchman_cli = Some(dir.path().join("no-dutchman").to_string_lossy().into_owned());

        // The conversion job claims the version the way
        // queue_solidcraft_conversion does, so storing the design is not
        // superseded.
        let mut job = job_with(
            "cad.solidcraft",
            serde_json::json!({
                "version_id": version.id,
                "item_id": item.id,
                "filename": "panel.step",
                "router": true
            }),
        );
        job.org_id = org.id;
        // The job row exists (as queue_solidcraft_conversion creates it), so
        // the version can claim this job and store its design.
        sqlx::query(
            "INSERT INTO jobs (id, org_id, kind, payload, status) \
             VALUES ($1, $2, 'cad.solidcraft', $3, 'queued') ON CONFLICT (id) DO NOTHING",
        )
        .bind(job.id)
        .bind(org.id)
        .bind(job.payload.clone())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE file_versions SET derived_solidcraft_job_id = $2 WHERE id = $1")
            .bind(version.id)
            .bind(job.id)
            .execute(&pool)
            .await
            .unwrap();
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "the router conversion should store the design: {outcome:?}"
        );
        let Ok(artifact) = pdm_db::get_solidcraft_artifact(&pool, version.id).await else {
            return;
        };
        let Ok((want, _)) = store.put_content_addressed(b"restated-sc-bytes").await else {
            return;
        };
        assert_eq!(artifact.sha256.as_deref(), Some(want.as_str()));

        // The chain: one flat-pattern job for the same version, flagged router.
        let chained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE org_id = $1 AND kind = 'sheet.flat-pattern' \
             AND payload->>'version_id' = $2 AND payload->>'router' = 'true'",
        )
        .bind(org.id)
        .bind(version.id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
        assert_eq!(chained, 1, "the conversion should chain one router flat pattern");

        // A plain conversion (no router flag) does not chain.
        let version2 = match pdm_db::create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "plain conversion",
            None,
            "",
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut job2 = job_with(
            "cad.solidcraft",
            serde_json::json!({
                "version_id": version2.id,
                "item_id": item.id,
                "filename": "panel.step"
            }),
        );
        job2.org_id = org.id;
        sqlx::query(
            "INSERT INTO jobs (id, org_id, kind, payload, status) \
             VALUES ($1, $2, 'cad.solidcraft', $3, 'queued') ON CONFLICT (id) DO NOTHING",
        )
        .bind(job2.id)
        .bind(org.id)
        .bind(job2.payload.clone())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE file_versions SET derived_solidcraft_job_id = $2 WHERE id = $1")
            .bind(version2.id)
            .bind(job2.id)
            .execute(&pool)
            .await
            .unwrap();
        let (_keep, mut cancel) = cancel_idle();
        let outcome2 = run_job_kind(&pool, &store, &cfg, &job2, &mut cancel).await;
        assert!(
            matches!(&outcome2, Ok(Outcome::Done)),
            "the plain conversion should store the design: {outcome2:?}"
        );
        let plain: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE org_id = $1 AND kind = 'sheet.flat-pattern' \
             AND payload->>'version_id' = $2",
        )
        .bind(org.id)
        .bind(version2.id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
        assert_eq!(plain, 0, "a plain conversion should not chain a flat pattern");
    }

    /// A restated design (an Onshape STEP and the like) has no sheet-metal
    /// body: the flat-pattern job recognizes it as sheet metal (thickness from
    /// the geometry, pockets and cut-outs from the model) and exports it with
    /// the router layers, recording the Onshape provenance on the artifact.
    /// Needs a live DB (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn flat_pattern_recognizes_a_restated_design() {
        use std::os::unix::fs::PermissionsExt;
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok();
        let Some(url) = url else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping the recognize test");
            return;
        };
        let pool = match PgPoolOptions::new().max_connections(4).connect(&url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot connect to {url}: {e}");
                return;
            }
        };
        pdm_db::migrate(&pool).await.ok();
        let stamp = Uuid::new_v4().to_string();
        let org = match pdm_db::create_org(&pool, &format!("recognize-{stamp}")).await {
            Ok(o) => o,
            Err(_) => return,
        };
        let user = match pdm_db::create_user(
            &pool,
            org.id,
            &format!("rec-{stamp}@test.dev"),
            "Recognize Test",
            "editor",
            None,
        )
        .await
        {
            Ok(u) => u,
            Err(_) => return,
        };
        let project =
            match pdm_db::create_project(&pool, org.id, &format!("recognize-proj-{stamp}"), "")
                .await
            {
                Ok(p) => p,
                Err(_) => return,
            };
        let item = match pdm_db::create_item(
            &pool,
            org.id,
            project.id,
            None,
            &format!("BE-REC-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        {
            Ok(i) => i,
            Err(_) => return,
        };
        let file =
            match pdm_db::ensure_file(&pool, item.id, "panel.step", "application/step").await
            {
                Ok(f) => f,
                Err(_) => return,
            };
        let store = local_store().await;
        let Some(store) = store else { return };
        // The version's own file: the Onshape STEP. Its design is the converted
        // artifact below (the restatement the conversion step would store).
        let step = b"ISO-10303-21; restated panel".to_vec();
        let (sha, size) = match store.put_content_addressed(&step).await {
            Ok(v) => v,
            Err(_) => return,
        };
        let blob = match pdm_db::upload_blob(
            &pool,
            org.id,
            &sha,
            i64::try_from(size).unwrap_or(1),
            &sha,
        )
        .await
        {
            Ok(b) => b,
            Err(_) => return,
        };
        let version = match pdm_db::create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "Onshape STEP onshape-doc-1/onshape-elem-1",
            None,
            "",
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };
        // The converted design, stored the way the conversion job stores it.
        let (design_sha, design_size) = match store.put_content_addressed(b"restated-sc").await {
            Ok(v) => v,
            Err(_) => return,
        };
        if pdm_db::upload_blob(
            &pool,
            org.id,
            &design_sha,
            i64::try_from(design_size).unwrap_or(1),
            &design_sha,
        )
        .await
        .is_err()
        {
            return;
        }
        // The converted design, stored the way the conversion job stores it:
        // the claiming job row exists (the FK on derived_solidcraft_job_id),
        // then the artifact sha points at it.
        let claim = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (id, org_id, kind, payload, status) \
             VALUES ($1, $2, 'cad.solidcraft', $3, 'done') \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(claim)
        .bind(org.id)
        .bind(serde_json::json!({ "version_id": version.id }))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE file_versions SET derived_solidcraft_job_id = $2, \
             derived_solidcraft_sha256 = $3, derived_solidcraft_size_bytes = $4 WHERE id = $1",
        )
        .bind(version.id)
        .bind(claim)
        .bind(&design_sha)
        .bind(i64::try_from(design_size).unwrap_or(1))
        .execute(&pool)
        .await
        .unwrap();

        // A stand-in solidcraft-cli answering the worker's probes: the sheet
        // metal probe fails ("no sheet metal body"), the measure and face
        // probes name one body with a +Z top face, and the export run writes a
        // SolidCraft-style flat pattern (outline, cut-outs, a top pocket).
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        let fake = dir.path().join("solidcraft-cli");
        let written = std::fs::write(
            &fake,
            r##"#!/bin/sh
cmd="$1"; shift
script=""
report=""
while [ $# -gt 0 ]; do
  case "$1" in
    --in|--out|--save) shift 2 ;;
    --json-out) report="$2"; shift 2 ;;
    --quiet|--results|--timings) shift ;;
    *) script="$1"; shift ;;
  esac
done
case "$cmd" in
  run)
    if grep -q "sheet.flat_pattern" "$script"; then
      echo "error: there is no sheet metal body" >&2
      exit 1
    fi
    if grep -q "inspect.measure" "$script"; then
      echo '[{"bodies":[{"name":"Panel","bbox":{"min":[0,0,0],"max":[150,100,19]}}],"body_count":1}]'
      exit 0
    fi
    if grep -q "model.faces" "$script"; then
      echo '[{"body":"Panel","faces":[{"surface_type":"plane","plane_normal":[0,0,1],"area":14242.9,"point":[10,10,19]}]}]'
      exit 0
    fi
    target=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$script")
    [ -n "$target" ] || exit 2
    cat > "$target" <<'DXF'
0
SECTION
2
TABLES
0
TABLE
2
LAYER
0
LAYER
2
OUTLINE
70
0
0
LAYER
2
CUT
70
0
0
LAYER
2
POCKET_TOP_Z12.650000_TO_19.000000_MM
70
0
0
ENDTAB
0
ENDSEC
0
SECTION
2
ENTITIES
0
LINE
8
OUTLINE
10
0
20
0
11
150
21
0
0
LINE
8
OUTLINE
10
150
20
0
11
150
21
100
0
LINE
8
OUTLINE
10
150
20
100
11
0
21
100
0
LINE
8
OUTLINE
10
0
20
100
11
0
21
0
0
LINE
8
CUT
10
30
20
30
11
40
21
30
0
LINE
8
POCKET_TOP_Z12.650000_TO_19.000000_MM
10
60
20
40
11
90
21
40
0
ENDSEC
0
EOF
DXF
    if [ -n "$report" ]; then
      printf '%s' '{"results":[],"timings":[],"total_ms":0}' > "$report"
    fi
    exit 0
    ;;
esac
exit 0
"##,
        );
        let Ok(()) = written
            .and_then(|_| std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)))
        else {
            return;
        };
        let Some(cli) = fake.to_str() else {
            return;
        };

        let cfg = cfg_with_cli(Some(cli));
        let mut job = job_with(
            "sheet.flat-pattern",
            serde_json::json!({
                "version_id": version.id,
                "item_id": item.id,
                "filename": "panel.step",
                "router": true
            }),
        );
        job.org_id = org.id;
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "the flat pattern should generate from the restated design: {outcome:?}"
        );

        // Attached to the item, with the router layers and the provenance.
        let spec = pdm_db::get_item_sheet_metal(&pool, org.id, item.id)
            .await
            .unwrap();
        let Some(sha) = spec.and_then(|s| s.flat_pattern_sha) else {
            panic!("the flat pattern should be attached to the item");
        };
        let Ok(data) = store.get_by_sha(&sha).await else {
            panic!("the flat pattern blob should be stored");
        };
        let dxf = String::from_utf8_lossy(&data).to_string();
        assert!(dxf.contains("OUTLINE"), "the outline layer stays: {dxf}");
        assert!(dxf.contains("THROUGH"), "the cut-outs become THROUGH: {dxf}");
        assert!(
            dxf.contains("DEPTH_6.35"),
            "the 19 − 12.65 pocket becomes DEPTH_6.35: {dxf}"
        );
        assert!(!dxf.contains("POCKET_"), "no SolidCraft layer survives: {dxf}");
        let artifacts = pdm_db::list_flat_pattern_artifacts(&pool, org.id, item.id)
            .await
            .unwrap();
        let art = artifacts
            .first()
            .unwrap_or_else(|| panic!("one artifact should be recorded"));
        assert_eq!(art.file_version_id, version.id, "the artifact pins the version");
        assert_eq!(art.unit, "mm");
        assert!(
            art.notes.starts_with("Onshape STEP onshape-doc-1/onshape-elem-1"),
            "the provenance is recorded: {}",
            art.notes
        );
        assert!(
            art.generator.contains("sheet.recognize") && art.generator.contains("router layers"),
            "the generator names what ran: {}",
            art.generator
        );
        // SolidCraft named no change in this design, so the inputs keep their three keys.
        let inputs = flat_output_inputs(&pool, item.id).await;
        assert!(
            inputs.get(pdm_solidcraft_rebuilt::REBUILT_KEY).is_none(),
            "a design SolidCraft did not rebuild has no rebuilt key: {inputs}"
        );
    }

    /// A `.sc` design: a ZIP archive whose `document.json` holds `doc`.
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn zip_design(doc: &serde_json::Value) -> Vec<u8> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            writer
                .start_file("document.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(doc.to_string().as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        buf
    }

    #[test]
    fn rebuilt_of_report_sorts_the_lines_and_fails_closed() {
        let sketches: std::collections::BTreeSet<String> =
            ["Loose".to_string()].into_iter().collect();
        let body = "Panel came out differently when this version of SolidCraft rebuilt the design (its corner at (0.000, 0.000, 0.000) moved or is gone; volume 1.000 mm³ saved, 1.000 mm³ rebuilt): the rebuilt body is used";
        let sketch = "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";

        let report = serde_json::json!({ "rebuilt_differently": [body, sketch] });
        let got = rebuilt_of_report(Ok(report), &sketches);
        assert_eq!(got.lines, vec![body.to_string(), sketch.to_string()]);
        assert_eq!(got.bodies, vec![body.to_string()], "the body line is a body line");
        assert_eq!(got.sketches, vec![sketch.to_string()], "the sketch line is a sketch line");

        let none = rebuilt_of_report(Ok(serde_json::json!({ "results": [] })), &sketches);
        assert!(none.is_empty(), "no key gives no lines");

        let array = rebuilt_of_report(Ok(serde_json::json!(["rebuilt_differently"])), &sketches);
        assert_eq!(array.lines.len(), 1, "an array report gives one line");
        assert!(array.lines[0].contains("not a JSON object"), "{:?}", array.lines);
        assert!(array.changes_bodies(), "the unread line counts as a body line");

        let not_a_list = rebuilt_of_report(
            Ok(serde_json::json!({ "rebuilt_differently": "Panel moved" })),
            &sketches,
        );
        assert_eq!(not_a_list.lines.len(), 1, "a key that is not a list gives one line");
        assert!(not_a_list.lines[0].contains("not a list"), "{:?}", not_a_list.lines);
        assert!(not_a_list.changes_bodies(), "it counts as a body line");

        assert!(refuses_report_options(b"error: run doesn't take --timings (it takes --in)"));
        assert!(!refuses_report_options(b"error: --json-out /x/report.json: permission denied"));
        assert!(!refuses_report_options(b"error: there is no sheet metal body"));

        let missing = rebuilt_of_report(Err("no file".to_string()), &sketches);
        assert_eq!(missing.lines.len(), 1);
        assert!(missing.lines[0].contains("(no file)"), "{:?}", missing.lines);
        assert!(missing.changes_bodies());
    }

    #[test]
    fn design_sketch_names_read_the_document_of_a_design() {
        let doc = serde_json::json!({
            "features": [
                { "type": "sketch", "name": "Loose" },
                { "type": "extrude", "name": "Extrude1" },
            ]
        });
        let design = zip_design(&doc);
        let expected: std::collections::BTreeSet<String> =
            ["Loose".to_string()].into_iter().collect();
        assert_eq!(design_sketch_names(&design), expected);
        assert!(design_sketch_names(b"not a zip").is_empty(), "bytes that are not a ZIP");
        assert_eq!(
            design_sketch_names(doc.to_string().as_bytes()),
            expected,
            "a design that is plain JSON"
        );
    }

    /// The test pool with the schema, or `None` when PDM_TEST_DATABASE_URL is unset or unreachable.
    async fn flat_test_pool() -> Option<PgPool> {
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok()?;
        let pool = PgPoolOptions::new().max_connections(4).connect(&url).await.ok()?;
        pdm_db::migrate(&pool).await.ok();
        Some(pool)
    }

    /// The `inputs` of the flat-pattern output row of an item.
    #[allow(clippy::unwrap_used, clippy::panic)]
    async fn flat_output_inputs(pool: &PgPool, item_id: Uuid) -> serde_json::Value {
        let text: String = sqlx::query_scalar(
            "SELECT inputs::text FROM item_outputs WHERE item_id = $1 AND kind = $2",
        )
        .bind(item_id)
        .bind(pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF)
        .fetch_one(pool)
        .await
        .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// A restated panel with its converted design `design` (the `.sc` bytes): the org, the item and
    /// the version ids. The version is a STEP file, so the job uses the converted design.
    async fn flat_fixture(
        pool: &PgPool,
        store: &Arc<BlobStore>,
        design: &[u8],
    ) -> Option<(Uuid, Uuid, Uuid)> {
        let stamp = Uuid::new_v4().to_string();
        let org = pdm_db::create_org(pool, &format!("rebuilt-{stamp}")).await.ok()?;
        let user = pdm_db::create_user(
            pool,
            org.id,
            &format!("rebuilt-{stamp}@test.dev"),
            "Rebuilt Test",
            "editor",
            None,
        )
        .await
        .ok()?;
        let project = pdm_db::create_project(pool, org.id, &format!("rebuilt-proj-{stamp}"), "")
            .await
            .ok()?;
        let item = pdm_db::create_item(
            pool,
            org.id,
            project.id,
            None,
            &format!("BE-RB-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        .ok()?;
        let file = pdm_db::ensure_file(pool, item.id, "panel.step", "application/step")
            .await
            .ok()?;
        let step = format!("ISO-10303-21; restated panel {stamp}").into_bytes();
        let (sha, size) = store.put_content_addressed(&step).await.ok()?;
        let blob = pdm_db::upload_blob(pool, org.id, &sha, i64::try_from(size).ok()?, &sha)
            .await
            .ok()?;
        let version = pdm_db::create_version(
            pool,
            file.id,
            blob.id,
            user.id,
            "Onshape STEP onshape-doc-1/onshape-elem-1",
            None,
            "",
            false,
        )
        .await
        .ok()?;
        let (design_sha, design_size) = store.put_content_addressed(design).await.ok()?;
        pdm_db::upload_blob(
            pool,
            org.id,
            &design_sha,
            i64::try_from(design_size).ok()?,
            &design_sha,
        )
        .await
        .ok()?;
        // The claiming job row exists (the FK on derived_solidcraft_job_id), then the
        // converted design points at it.
        let claim = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (id, org_id, kind, payload, status) \
             VALUES ($1, $2, 'cad.solidcraft', $3, 'done') \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(claim)
        .bind(org.id)
        .bind(serde_json::json!({ "version_id": version.id }))
        .execute(pool)
        .await
        .ok()?;
        sqlx::query(
            "UPDATE file_versions SET derived_solidcraft_job_id = $2, \
             derived_solidcraft_sha256 = $3, derived_solidcraft_size_bytes = $4 WHERE id = $1",
        )
        .bind(version.id)
        .bind(claim)
        .bind(&design_sha)
        .bind(i64::try_from(design_size).ok()?)
        .execute(pool)
        .await
        .ok()?;
        Some((org.id, item.id, version.id))
    }

    /// Writes a stand-in CLI script to `fake`, makes it executable and returns its path.
    #[cfg(unix)]
    fn write_fake_cli(fake: &std::path::Path, script: &str) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(fake, script).ok()?;
        std::fs::set_permissions(fake, std::fs::Permissions::from_mode(0o755)).ok()?;
        fake.to_str().map(str::to_string)
    }

    /// SolidCraft's export run writes its JSON report. The output row keeps its texts: all of
    /// them in `rebuilt_differently`, and the body text alone in `rebuilt_bodies`. Needs a live DB
    /// (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    async fn flat_pattern_records_what_solidcraft_rebuilt() {
        let Some(pool) = flat_test_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set or unreachable; skipping the rebuilt-texts test");
            return;
        };
        let Some(store) = local_store().await else {
            return;
        };
        let body = "Panel came out differently when this version of SolidCraft rebuilt the design (its corner at (0.000, 0.000, 0.000) moved or is gone; volume 1.000 mm³ saved, 1.000 mm³ rebuilt): the rebuilt body is used";
        let sketch = "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";
        let design = zip_design(&serde_json::json!({
            "features": [ { "type": "sketch", "name": "Loose" } ]
        }));
        let Some((org_id, item_id, version_id)) = flat_fixture(&pool, &store, &design).await
        else {
            return;
        };
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        // The export run writes the DXF and a report with one body text and one sketch text.
        let script = r##"#!/bin/sh
cmd="$1"; shift
script=""
report=""
while [ $# -gt 0 ]; do
  case "$1" in
    --in|--out|--save) shift 2 ;;
    --json-out) report="$2"; shift 2 ;;
    --quiet|--results|--timings) shift ;;
    *) script="$1"; shift ;;
  esac
done
target=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$script")
[ -n "$target" ] || exit 2
printf '0\nSECTION\n2\nENTITIES\n0\nLINE\n8\nOUTLINE\n10\n0\n20\n0\n11\n150\n21\n0\n0\nENDSEC\n0\nEOF\n' > "$target"
[ -n "$report" ] && printf '%s' '__REPORT__' > "$report"
exit 0
"##
        .replace(
            "__REPORT__",
            &serde_json::json!({ "rebuilt_differently": [body, sketch] }).to_string(),
        );
        let Some(cli) = write_fake_cli(&dir.path().join("solidcraft-cli"), &script) else {
            return;
        };

        let cfg = cfg_with_cli(Some(cli.as_str()));
        let mut job = job_with(
            "sheet.flat-pattern",
            serde_json::json!({
                "version_id": version_id,
                "item_id": item_id,
                "filename": "panel.step"
            }),
        );
        job.org_id = org_id;
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "the flat pattern should generate: {outcome:?}"
        );

        let inputs = flat_output_inputs(&pool, item_id).await;
        assert_eq!(inputs["rebuilt_differently"], serde_json::json!([body, sketch]));
        assert_eq!(inputs["rebuilt_bodies"], serde_json::json!([body]));

        let spec = pdm_db::get_item_sheet_metal(&pool, org_id, item_id)
            .await
            .unwrap();
        let Some(sha) = spec.and_then(|s| s.flat_pattern_sha) else {
            panic!("the flat pattern should be attached to the item");
        };
        let Ok(dxf) = store.get_by_sha(&sha).await else {
            panic!("the flat pattern blob should be stored");
        };
        assert!(String::from_utf8_lossy(&dxf).contains("OUTLINE"), "the new DXF is stored");

        // A hand-attached DXF with the same bytes for the same version comes later. It has no
        // texts, and it must not hide the texts of the generated flat pattern.
        pdm_db::create_item_output(
            &pool,
            org_id,
            item_id,
            pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF,
            &sha,
            i64::try_from(dxf.len()).unwrap(),
            version_id,
            "uploaded",
            "attached by hand",
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let key = (item_id, version_id, sha.clone());
        let texts = pdm_db::flat_pattern_rebuilt_texts(&pool, org_id, std::slice::from_ref(&key))
            .await
            .unwrap();
        assert_eq!(
            texts.get(&key).map(|(_, bodies)| bodies.clone()),
            Some(vec![body.to_string()]),
            "the generated flat pattern keeps its texts after a hand-attached copy"
        );
    }

    /// An older CLI refuses the report options. The job runs it again without them, makes the DXF
    /// and records no rebuilt texts. Needs a live DB (PDM_TEST_DATABASE_URL); skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    async fn flat_pattern_runs_an_old_cli_without_the_report() {
        let Some(pool) = flat_test_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set or unreachable; skipping the old-CLI test");
            return;
        };
        let Some(store) = local_store().await else {
            return;
        };
        let design = zip_design(&serde_json::json!({ "features": [] }));
        let Some((org_id, item_id, version_id)) = flat_fixture(&pool, &store, &design).await
        else {
            return;
        };
        let Ok(dir) = tempfile::tempdir() else {
            return;
        };
        // Any run with --timings is refused the way an old CLI refuses it. The other run
        // writes the DXF.
        let script = r##"#!/bin/sh
cmd="$1"; shift
script="$1"
case " $* " in
  *" --timings "*)
    echo "error: run doesn't take --timings (it takes --in, --out)" >&2
    exit 1
    ;;
esac
target=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$script")
[ -n "$target" ] || exit 2
printf '0\nSECTION\n2\nENTITIES\n0\nLINE\n8\nOUTLINE\n10\n0\n20\n0\n11\n150\n21\n0\n0\nENDSEC\n0\nEOF\n' > "$target"
exit 0
"##;
        let Some(cli) = write_fake_cli(&dir.path().join("solidcraft-cli"), script) else {
            return;
        };

        let cfg = cfg_with_cli(Some(cli.as_str()));
        let mut job = job_with(
            "sheet.flat-pattern",
            serde_json::json!({
                "version_id": version_id,
                "item_id": item_id,
                "filename": "panel.step"
            }),
        );
        job.org_id = org_id;
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "an old CLI should still generate the flat pattern: {outcome:?}"
        );

        let spec = pdm_db::get_item_sheet_metal(&pool, org_id, item_id)
            .await
            .unwrap();
        let Some(sha) = spec.and_then(|s| s.flat_pattern_sha) else {
            panic!("the flat pattern should be attached to the item");
        };
        let Ok(dxf) = store.get_by_sha(&sha).await else {
            panic!("the flat pattern blob should be stored");
        };
        assert!(String::from_utf8_lossy(&dxf).contains("OUTLINE"), "the DXF is stored");
        let inputs = flat_output_inputs(&pool, item_id).await;
        assert!(
            inputs.get(pdm_solidcraft_rebuilt::REBUILT_KEY).is_none(),
            "no report, no rebuilt key: {inputs}"
        );
    }

    /// Live: the job with a real solidcraft-cli on a sheet metal design that an older SolidCraft
    /// saved. Set PDM_LIVE_SOLIDCRAFT_CLI (the CLI), PDM_TEST_SC_REBUILT_SHEET_DESIGN (the design)
    /// and PDM_LIVE_REBUILT_EXPECT: "rebuilt" when this CLI rebuilds a body of the design with
    /// another shape, "same" when it does not. Needs PDM_TEST_DATABASE_URL. Skipped otherwise.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    async fn live_flat_pattern_of_a_design_that_solidcraft_rebuilt() {
        let (Ok(cli), Ok(design), Ok(expect)) = (
            std::env::var("PDM_LIVE_SOLIDCRAFT_CLI"),
            std::env::var("PDM_TEST_SC_REBUILT_SHEET_DESIGN"),
            std::env::var("PDM_LIVE_REBUILT_EXPECT"),
        ) else {
            eprintln!(
                "PDM_LIVE_SOLIDCRAFT_CLI, PDM_TEST_SC_REBUILT_SHEET_DESIGN or PDM_LIVE_REBUILT_EXPECT \
                 not set; skipping the live rebuilt flat pattern test"
            );
            return;
        };
        let Some(pool) = flat_test_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set or unreachable; skipping the live test");
            return;
        };
        let Some(store) = local_store().await else {
            panic!("no local blob store");
        };
        let bytes = std::fs::read(&design).unwrap();
        let Some((org_id, item_id, version_id)) = flat_fixture(&pool, &store, &bytes).await else {
            panic!("the test item was not made");
        };
        let cfg = cfg_with_cli(Some(cli.as_str()));
        let mut job = job_with(
            "sheet.flat-pattern",
            serde_json::json!({
                "version_id": version_id,
                "item_id": item_id,
                "filename": "panel.step"
            }),
        );
        job.org_id = org_id;
        let (_keep, mut cancel) = cancel_idle();
        let outcome = run_job_kind(&pool, &store, &cfg, &job, &mut cancel).await;
        assert!(
            matches!(&outcome, Ok(Outcome::Done)),
            "the flat pattern should generate: {outcome:?}"
        );
        let spec = pdm_db::get_item_sheet_metal(&pool, org_id, item_id)
            .await
            .unwrap();
        assert!(
            spec.and_then(|s| s.flat_pattern_sha).is_some(),
            "the DXF is made either way"
        );
        let inputs = flat_output_inputs(&pool, item_id).await;
        eprintln!("live flat pattern inputs ({expect}): {inputs}");
        let (all, bodies) = pdm_core::rebuilt_texts(&inputs);
        match expect.as_str() {
            "rebuilt" => {
                assert!(!bodies.is_empty(), "a changed body is named: {inputs}");
                assert!(
                    bodies.len() < all.len(),
                    "the sketch lines are kept apart from the body lines: {inputs}"
                );
            }
            "same" => assert!(
                inputs.get(pdm_solidcraft_rebuilt::REBUILT_KEY).is_none(),
                "a CLI that does not rebuild the design adds no key: {inputs}"
            ),
            other => panic!("PDM_LIVE_REBUILT_EXPECT must be rebuilt or same, not {other}"),
        }
    }

    fn face(normal: [f64; 3], point: [f64; 3], area: f64) -> FaceInfo {
        FaceInfo {
            normal,
            point,
            area,
        }
    }

    #[test]
    #[allow(clippy::panic)]
    fn up_face_is_the_pocket_side_in_every_pose() {
        // Flat: pockets open from the +Z face.
        let faces = vec![
            face([0.0, 0.0, 1.0], [0.0, 0.0, 19.0], 10000.0),
            face([0.0, 0.0, -1.0], [0.0, 0.0, 0.0], 10000.0),
            face([0.0, 0.0, 1.0], [0.0, 0.0, 12.65], 100.0),
        ];
        match select_up_face(&faces, Some(19.0)) {
            Ok(UpFaceChoice::Face(p, t)) => {
                assert_eq!(p, [0.0, 0.0, 19.0]);
                assert_eq!(t, Some(19.0));
            }
            _ => panic!("pocket side up"),
        }
        // On edge: the sheet faces point along ±X, pockets open from +X.
        let faces = vec![
            face([1.0, 0.0, 0.0], [19.0, 0.0, 0.0], 10000.0),
            face([-1.0, 0.0, 0.0], [0.0, 0.0, 0.0], 10000.0),
            face([1.0, 0.0, 0.0], [12.65, 0.0, 0.0], 100.0),
        ];
        match select_up_face(&faces, Some(19.0)) {
            Ok(UpFaceChoice::Face(p, _)) => assert_eq!(p, [19.0, 0.0, 0.0]),
            _ => panic!("pocket side up on edge"),
        }
        // Upside down: pockets open from the -Z face.
        let faces = vec![
            face([0.0, 0.0, -1.0], [0.0, 0.0, 0.0], 10000.0),
            face([0.0, 0.0, 1.0], [0.0, 0.0, 19.0], 10000.0),
            face([0.0, 0.0, -1.0], [0.0, 0.0, 6.35], 100.0),
        ];
        match select_up_face(&faces, Some(19.0)) {
            Ok(UpFaceChoice::Face(p, _)) => assert_eq!(p, [0.0, 0.0, 0.0]),
            _ => panic!("pocket side up upside down"),
        }
        // Pockets from both sheet faces: two setups.
        let faces = vec![
            face([0.0, 0.0, 1.0], [0.0, 0.0, 19.0], 10000.0),
            face([0.0, 0.0, -1.0], [0.0, 0.0, 0.0], 10000.0),
            face([0.0, 0.0, 1.0], [0.0, 0.0, 12.65], 100.0),
            face([0.0, 0.0, -1.0], [0.0, 0.0, 6.35], 100.0),
        ];
        assert!(matches!(
            select_up_face(&faces, Some(19.0)),
            Ok(UpFaceChoice::BothSides)
        ));
    }

    #[test]
    #[allow(clippy::panic)]
    fn up_face_without_pockets_is_the_positive_axis_sheet_face() {
        let faces = vec![
            face([-1.0, 0.0, 0.0], [0.0, 0.0, 0.0], 10000.0),
            face([1.0, 0.0, 0.0], [19.0, 0.0, 0.0], 10000.0),
        ];
        match select_up_face(&faces, Some(19.0)) {
            Ok(UpFaceChoice::Face(p, _)) => assert_eq!(p, [19.0, 0.0, 0.0]),
            _ => panic!("positive-axis sheet face"),
        }
    }

    #[test]
    fn up_face_refuses_a_body_with_no_sheet_face_pair() {
        let faces = vec![
            face([1.0, 0.0, 0.0], [10.0, 0.0, 0.0], 100.0),
            face([0.0, 1.0, 0.0], [0.0, 10.0, 0.0], 100.0),
        ];
        assert!(select_up_face(&faces, None).is_err());
    }
}
