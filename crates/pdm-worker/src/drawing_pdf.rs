//! `drawing.pdf`: one PDF for each drawing of a release.
//!
//! The job reads each drawing file of the release from a copy in memory,
//! writes the copies and the files they link to into a temporary folder, and
//! runs the SolidCraft CLI on that folder. The CLI sets the release data in
//! the title block of each sheet and exports the drawing as a PDF. A stored
//! file never changes: the PDF is a new blob, recorded as a release output.

use std::collections::BTreeSet;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use pdm_core::{Job, PdmError};
use pdm_storage::BlobStore;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use super::{Cancel, ProcessRun, WorkerConfig, cad_cli_tool_enabled, limited_command, run_process};

/// The most `..` parts a source path may start with.
const MAX_LEADING_UP: usize = 16;

/// One drawing inside a design or drawing file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrawingEntry {
    pub id: String,
    pub name: String,
    /// The linked file paths of the drawing (only sources that have a path).
    pub sources: Vec<String>,
}

/// Which pinned version a linked file path points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceMatch {
    One(usize),
    None,
    Many,
}

/// The release text of one drawing's title block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseText {
    pub label: String,
    pub status: String,
    pub description: String,
    pub designer: String,
    pub checker: String,
    pub date: String,
    pub part_number: String,
}

/// Read the drawings of one file, by its extension (case does not matter).
/// `.scdwg` holds one drawing. `.sc`, `.scprt` and `.scasm` hold one drawing
/// for each `drawings/*.json` entry. A plain JSON design (not a ZIP) holds one
/// drawing for each element of its top-level `drawings` array. Other
/// extensions hold none.
pub(crate) fn read_drawings(bytes: &[u8], filename: &str) -> Result<Vec<DrawingEntry>, String> {
    let ext = file_extension(filename);
    match ext.as_str() {
        "scdwg" => {
            let json = if bytes.starts_with(b"PK") {
                let mut archive = open_zip(bytes)?;
                let text = read_zip_entry(&mut archive, "drawing.json")?;
                parse_json(&text)?
            } else {
                let json = parse_json(&String::from_utf8_lossy(bytes))?;
                let format = json
                    .get("format")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !format.starts_with("solidcraft-drawing/") {
                    return Err("not a SolidCraft drawing file".into());
                }
                json
            };
            Ok(vec![drawing_entry(&json, filename)])
        }
        "sc" | "scprt" | "scasm" => {
            if !bytes.starts_with(b"PK") {
                let json = parse_json(&String::from_utf8_lossy(bytes))?;
                let elements = match json.get("drawings") {
                    None | Some(Value::Null) => return Ok(Vec::new()),
                    Some(Value::Array(items)) => items,
                    Some(_) => return Err("the design's drawings is not an array".into()),
                };
                return Ok(elements
                    .iter()
                    .enumerate()
                    .map(|(index, element)| drawing_entry(element, &format!("drawing-{index}")))
                    .collect());
            }
            let mut archive = open_zip(bytes)?;
            let mut names: Vec<String> = archive
                .file_names()
                .filter(|name| name.starts_with("drawings/") && name.ends_with(".json"))
                .map(str::to_string)
                .collect();
            names.sort();
            let mut entries = Vec::with_capacity(names.len());
            for name in names {
                let text = read_zip_entry(&mut archive, &name)?;
                let json = parse_json(&text)?;
                let fallback = name
                    .trim_start_matches("drawings/")
                    .trim_end_matches(".json")
                    .to_string();
                entries.push(drawing_entry(&json, &fallback));
            }
            Ok(entries)
        }
        _ => Ok(Vec::new()),
    }
}

fn file_extension(filename: &str) -> String {
    filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn open_zip(bytes: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>, String> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("not a readable ZIP file: {e}"))
}

fn read_zip_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<String, String> {
    let mut file = archive
        .by_name(name)
        .map_err(|e| format!("{name} is missing: {e}"))?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| format!("{name} is not readable: {e}"))?;
    Ok(text)
}

fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("bad drawing JSON: {e}"))
}

/// A drawing JSON object. The id and name fall back to the given text.
fn drawing_entry(json: &Value, fallback: &str) -> DrawingEntry {
    let text = |key: &str| {
        json.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let id = text("id").unwrap_or_else(|| fallback.to_string());
    let name = text("name").unwrap_or_else(|| id.clone());
    let sources = json
        .get("sources")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("path").and_then(Value::as_str))
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    DrawingEntry { id, name, sources }
}

/// Split a linked file path into parts. Leading `..` parts stay, and a later
/// `..` pops the part before it. Refused: an empty path, a NUL, an absolute
/// path, a drive letter, a path with no parts, or more than 16 leading `..`.
pub(crate) fn resolve_source(source: &str) -> Result<Vec<String>, String> {
    if source.is_empty() {
        return Err("the path is empty".into());
    }
    if source.contains('\0') {
        return Err("the path has a NUL character".into());
    }
    if source.starts_with('/') || source.starts_with('\\') {
        return Err("the path is absolute".into());
    }
    let bytes = source.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("the path starts with a drive letter".into());
    }
    let mut parts: Vec<String> = Vec::new();
    for part in source.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                let top_is_normal = parts.last().is_some_and(|last| last != "..");
                if top_is_normal {
                    parts.pop();
                } else {
                    parts.push("..".to_string());
                }
            }
            normal => parts.push(normal.to_string()),
        }
    }
    if parts.is_empty() {
        return Err("the path has no file name".into());
    }
    if parts.iter().take_while(|part| *part == "..").count() > MAX_LEADING_UP {
        return Err("the path goes up more than 16 folders".into());
    }
    Ok(parts)
}

/// Find the pinned version that a source path names. The match is on the
/// file name only (the last part), without regard to case.
pub(crate) fn match_source(
    source_parts: &[String],
    candidates: &[pdm_db::ReferenceFile],
) -> SourceMatch {
    let Some(last) = source_parts.last() else {
        return SourceMatch::None;
    };
    let hits: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.filename.eq_ignore_ascii_case(last))
        .map(|(index, _)| index)
        .collect();
    match hits.as_slice() {
        [] => SourceMatch::None,
        [one] => SourceMatch::One(*one),
        _ => SourceMatch::Many,
    }
}

/// The version and blob that a matched source gives the drawing. When the pinned version is an
/// older version of the released part, the drawing draws the released version, and the second
/// value names the version that the drawing pinned.
pub(crate) fn staged_source(
    candidate: &pdm_db::ReferenceFile,
    release: &pdm_db::ReleaseDrawingContext,
) -> (Uuid, String, Option<Uuid>) {
    if candidate.file_id == release.file_id && candidate.version_id != release.version_id {
        (
            release.version_id,
            release.version_sha256.clone(),
            Some(candidate.version_id),
        )
    } else {
        (candidate.version_id, candidate.sha256.clone(), None)
    }
}

/// The release text of a title block. A production release is "Released";
/// a preliminary release is "Preliminary". The date is the UTC release date.
pub(crate) fn release_text(
    kind: &str,
    label: &str,
    part_number: &str,
    designer: &str,
    checker: &str,
    released_at: DateTime<Utc>,
) -> ReleaseText {
    let (status, description) = if kind == "preliminary" {
        ("Preliminary", "Preliminary release")
    } else {
        ("Released", "Production release")
    };
    ReleaseText {
        label: label.to_string(),
        status: status.to_string(),
        description: description.to_string(),
        designer: designer.to_string(),
        checker: checker.to_string(),
        date: released_at.format("%Y-%m-%d").to_string(),
        part_number: part_number.to_string(),
    }
}

/// The script that opens a drawing and reads its sheets and links.
pub(crate) fn inspect_script(target: &str, drawing: Option<&str>) -> Value {
    let mut steps = vec![json!({"command": "doc.open", "params": {"path": target}})];
    if let Some(drawing) = drawing {
        steps.push(json!({
            "command": "drawing.open",
            "params": {"drawing": drawing, "reply": "short"}
        }));
    }
    steps.push(json!({"command": "drawing.inspect", "params": {}}));
    steps.push(json!({"command": "component.links", "params": {}}));
    Value::Array(steps)
}

/// The script that sets the release text and exports the drawing as a PDF.
/// The status is set only on the sheets in `status_sheets`.
pub(crate) fn export_script(
    target: &str,
    drawing: Option<&str>,
    text: &ReleaseText,
    status_sheets: &[String],
    out_pdf: &str,
) -> Value {
    let mut steps = vec![json!({"command": "doc.open", "params": {"path": target}})];
    if let Some(drawing) = drawing {
        steps.push(json!({
            "command": "drawing.open",
            "params": {"drawing": drawing, "reply": "short"}
        }));
    }
    steps.push(json!({
        "command": "drawing.properties.set",
        "params": {"values": {"part_number": text.part_number, "revision": text.label}}
    }));
    steps.push(json!({
        "command": "drawing.revise",
        "params": {"set": {
            "revision": text.label,
            "description": text.description,
            "designer": text.designer,
            "checker": text.checker,
            "date": text.date,
        }}
    }));
    for sheet in status_sheets {
        steps.push(json!({
            "command": "drawing.sheet.set",
            "params": {
                "sheet": sheet,
                "title_block_overrides": {"document_status": text.status}
            }
        }));
    }
    steps.push(json!({
        "command": "drawing.export",
        "params": {"format": "pdf", "path": out_pdf}
    }));
    Value::Array(steps)
}

/// The ids of the sheets whose title block has a text cell named
/// `document_status`. `inspect` is the `drawing.inspect` result.
pub(crate) fn status_sheets(inspect: &Value) -> Vec<String> {
    inspect
        .get("sheets")
        .and_then(Value::as_array)
        .map(|sheets| {
            sheets
                .iter()
                .filter(|sheet| {
                    title_block_cells(sheet).any(|cell| {
                        cell.get("name").and_then(Value::as_str) == Some("document_status")
                            && cell.get("kind").and_then(|kind| kind.get("text")).is_some()
                    })
                })
                .filter_map(|sheet| sheet.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The release cell names (of the six the job sets) that some sheet's title
/// block has, sorted and without repeats.
pub(crate) fn cells_set(inspect: &Value) -> Vec<String> {
    const RELEASE_CELLS: [&str; 6] = [
        "identification_number",
        "revision",
        "approved_by",
        "date_of_issue",
        "created_by",
        "document_status",
    ];
    let found: BTreeSet<String> = inspect
        .get("sheets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(title_block_cells)
        .filter_map(|cell| cell.get("name").and_then(Value::as_str))
        .filter(|name| RELEASE_CELLS.contains(name))
        .map(str::to_string)
        .collect();
    found.into_iter().collect()
}

/// The paths of the links that are missing or could not be read.
/// `links` is the `component.links` result.
pub(crate) fn missing_links(links: &Value) -> Vec<String> {
    links
        .get("links")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|link| {
                    let not_found = link.get("found").and_then(Value::as_bool) == Some(false);
                    let has_state = link.get("state").is_some_and(|state| !state.is_null());
                    not_found || has_state
                })
                .filter_map(|link| link.get("path").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The cells of a sheet's title block, or none when it has no title block.
fn title_block_cells(sheet: &Value) -> impl Iterator<Item = &Value> {
    sheet
        .get("title_block")
        .and_then(|block| block.get("cells"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The release PDF job. Makes one PDF for each drawing of the release that
/// does not have one yet. A failed drawing does not stop the others. When
/// any drawing fails, the job fails with the list; the PDFs made so far stay.
/// When the job ends, a `release.drawings` message goes to the outbox.
pub(crate) async fn make_release_drawings(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let result = make_release_drawings_run(pool, store, cfg, job, cancel).await;
    queue_release_drawings_message(pool, job, &result).await;
    result
}

/// Queues the `release.drawings` message of a job that ended: `ready` or `none` after a run that
/// worked, `failed` after the last try. A cancelled run and an earlier failed try queue nothing.
/// The message is best effort: an error is logged and the job's result does not change.
async fn queue_release_drawings_message(pool: &PgPool, job: &Job, result: &Result<(), PdmError>) {
    let Some(revision_id) = job
        .payload
        .get("revision_id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
    else {
        return;
    };
    let mut payload = json!({ "revision_id": revision_id, "job_id": job.id });
    match result {
        Ok(()) => {
            let count = match pdm_db::list_release_drawings(pool, job.org_id, revision_id).await {
                Ok(rows) => rows.len(),
                Err(e) => {
                    warn!(job = %job.id, error = %e, "release drawings message not queued");
                    return;
                }
            };
            payload["state"] = json!(if count > 0 { "ready" } else { "none" });
        }
        Err(PdmError::Cancelled) => return,
        Err(e) => {
            // The job retries until its last try, so only the last failed try ends it.
            if job.attempts + 1 < job.max_attempts {
                return;
            }
            payload["state"] = json!("failed");
            payload["error"] = json!(e.to_string().chars().take(300).collect::<String>());
        }
    }
    let release = match pdm_db::release_drawing_context(pool, job.org_id, revision_id).await {
        Ok(Some(release)) => release,
        Ok(None) => return,
        Err(e) => {
            warn!(job = %job.id, error = %e, "release drawings message not queued");
            return;
        }
    };
    payload["item_id"] = json!(release.item_id);
    if let Err(e) = pdm_db::enqueue_outbox(pool, job.org_id, "release.drawings", &payload).await {
        warn!(job = %job.id, error = %e, "release drawings message not queued");
    }
}

/// The body of the release PDF job. See [`make_release_drawings`].
async fn make_release_drawings_run(
    pool: &PgPool,
    store: &Arc<BlobStore>,
    cfg: &WorkerConfig,
    job: &Job,
    cancel: &mut Cancel,
) -> Result<(), PdmError> {
    let revision_id = job
        .payload
        .get("revision_id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| PdmError::Validation("missing or bad revision_id".into()))?;
    let made_later = job.payload.get("made_later").and_then(Value::as_bool) == Some(true);
    let release = pdm_db::release_drawing_context(pool, job.org_id, revision_id)
        .await?
        .ok_or_else(|| PdmError::NotFound("release".into()))?;
    let targets = pdm_db::release_drawing_targets(pool, job.org_id, revision_id).await?;

    // First pass: each target's blob and its drawings, read once and kept for the loop below.
    let mut read: Vec<TargetRead> = Vec::with_capacity(targets.len());
    for target in &targets {
        let entry = match store.get_by_sha(&target.sha256).await {
            Ok(bytes) => read_drawings(&bytes, &target.filename).map(|drawings| (bytes, drawings)),
            Err(e) => Err(e.to_string()),
        };
        read.push(entry);
    }
    // A release with no drawing needs no CLI. A target that cannot be read may hold a drawing,
    // so it keeps the job going and fails in the loop below.
    let has_drawing = read.iter().any(|entry| match entry {
        Ok((_, drawings)) => !drawings.is_empty(),
        Err(_) => true,
    });
    if !has_drawing {
        info!(revision = %revision_id, "release has no drawings");
        return Ok(());
    }

    let cli = cfg
        .solve_cli
        .as_deref()
        .filter(|cli| !cli.trim().is_empty())
        .ok_or_else(|| PdmError::BadRequest("SolidCraft CLI is not configured".into()))?;
    if !cad_cli_tool_enabled(pool).await {
        return Err(PdmError::BadRequest(
            "SolidCraft CLI is turned off in Settings › System".into(),
        ));
    }

    let work = tempfile::Builder::new()
        .prefix("pdm-dwg-")
        .tempdir()
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let run = CliRun {
        path: cli,
        cfg,
        work: work.path(),
    };
    let cli_version = cli_version(&run, cancel).await?;
    let generator = format!("{cli_version} drawing.export");

    let mut total = 0usize;
    let mut made = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for (n, (target, entry)) in targets.iter().zip(read).enumerate() {
        let (bytes, drawings) = match entry {
            Ok(entry) => entry,
            Err(reason) => {
                total += 1;
                failures.push(format!("{}: {reason}", target.filename));
                continue;
            }
        };
        let mut pending: Vec<Pending> = Vec::new();
        for (k, drawing) in drawings.into_iter().enumerate() {
            if pdm_db::release_drawing_exists(pool, revision_id, target.version_id, &drawing.id)
                .await?
            {
                continue;
            }
            let resolved = resolve_all(&drawing);
            pending.push(Pending {
                tag: format!("{n}-{k}"),
                drawing,
                failure: resolved.as_ref().err().cloned(),
                resolved,
                sources: Vec::new(),
            });
        }
        if pending.is_empty() {
            continue;
        }
        total += pending.len();

        // Layout: the target goes in the folder that holds `up` levels of
        // sub-folders, so that every leading `..` of a source stays inside
        // this target's folder.
        let up = pending
            .iter()
            .filter_map(|p| p.resolved.as_ref().ok())
            .flat_map(|sources| sources.iter())
            .map(|(_, parts)| parts.iter().take_while(|part| *part == "..").count())
            .max()
            .unwrap_or(0);
        let root_dir = run.work.join(format!("t{n}"));
        let mut target_dir = root_dir.clone();
        for level in 0..up {
            target_dir.push(format!("d{level}"));
        }
        let target_file = target_dir.join(safe_file_name(&target.filename));
        let mut written: BTreeSet<PathBuf> = BTreeSet::new();
        match write_read_only(&target_file, &bytes).await {
            Ok(()) => {
                written.insert(target_file.clone());
            }
            Err(reason) => {
                for p in pending.iter_mut() {
                    p.failure = Some(format!("the file was not written: {reason}"));
                }
            }
        }

        let candidates = pdm_db::version_reference_files(pool, target.version_id).await?;
        for p in pending.iter_mut() {
            if p.failure.is_some() {
                continue;
            }
            let Ok(sources) = p.resolved.clone() else {
                continue;
            };
            for (source, parts) in sources {
                match match_source(&parts, &candidates) {
                    SourceMatch::Many => {
                        p.failure = Some(format!("two pinned versions match source {source}"));
                        break;
                    }
                    SourceMatch::None => {
                        p.sources.push(json!({"path": source, "version_id": null}));
                    }
                    SourceMatch::One(index) => {
                        let Some(candidate) = candidates.get(index) else {
                            continue;
                        };
                        let (version_id, sha, pinned) = staged_source(candidate, &release);
                        let path = match source_path(&target_dir, &root_dir, &parts) {
                            Ok(path) => path,
                            Err(reason) => {
                                p.failure = Some(reason);
                                break;
                            }
                        };
                        if let Err(reason) = check_not_target(&path, &target_file) {
                            p.failure = Some(reason);
                            break;
                        }
                        if let Err(reason) = stage_source(store, &sha, &path, &mut written).await {
                            p.failure = Some(reason);
                            break;
                        }
                        p.sources.push(json!({
                            "path": source,
                            "version_id": version_id.to_string(),
                            "pinned_version_id": pinned.map(|id| id.to_string()),
                        }));
                    }
                }
            }
        }

        let is_scdwg = file_extension(&target.filename) == "scdwg";
        let job_row = DrawingJob {
            pool,
            store,
            org_id: job.org_id,
            revision_id,
            release: &release,
            target,
            generator: &generator,
            made_later,
        };
        for p in &pending {
            if cancel.is_set() {
                return Err(PdmError::Cancelled);
            }
            let result = match &p.failure {
                Some(reason) => Err(reason.clone()),
                None => export_and_store(&job_row, &run, cancel, p, &target_file, is_scdwg).await,
            };
            match result {
                Ok(()) => made += 1,
                Err(reason) => failures.push(format!("{}: {reason}", p.drawing.name)),
            }
            // An end request during a run shows up as a failed run. Report
            // the end, not the failure.
            if cancel.is_set() {
                return Err(PdmError::Cancelled);
            }
        }
    }

    if !failures.is_empty() {
        let failed = failures.len();
        let details = cap(&failures.join("; "), 1800);
        return Err(PdmError::Internal(format!(
            "release drawings: {failed} of {total} failed: {details}"
        )));
    }
    info!(revision = %revision_id, made, "release drawing PDFs made");
    Ok(())
}

/// One target's blob and its drawings, or the reason it cannot be read.
type TargetRead = Result<(Vec<u8>, Vec<DrawingEntry>), String>;

/// One drawing of one target, between the layout and the export.
struct Pending {
    /// Target and drawing index, for file names (`<target>-<drawing>`).
    tag: String,
    drawing: DrawingEntry,
    /// The linked file paths, each with its parts (`resolve_source`), or the
    /// refusal of one of them.
    resolved: Result<Vec<(String, Vec<String>)>, String>,
    /// Why this drawing cannot be made, if it cannot.
    failure: Option<String>,
    /// The linked files the drawing used, for the output record.
    sources: Vec<Value>,
}

/// The shared inputs of the drawings of one target.
struct DrawingJob<'a> {
    pool: &'a PgPool,
    store: &'a Arc<BlobStore>,
    org_id: Uuid,
    revision_id: Uuid,
    release: &'a pdm_db::ReleaseDrawingContext,
    target: &'a pdm_db::DrawingTarget,
    generator: &'a str,
    made_later: bool,
}

/// The SolidCraft CLI and the folders for one job.
struct CliRun<'a> {
    path: &'a str,
    cfg: &'a WorkerConfig,
    work: &'a Path,
}

/// What one export run produced.
struct Exported {
    pdf: Vec<u8>,
    /// The `drawing.inspect` result.
    inspect: Value,
    /// The `component.links` result.
    links: Value,
}

/// The CLI version (its first output line), or `solidcraft-cli` when it
/// cannot be read.
async fn cli_version(run: &CliRun<'_>, cancel: &mut Cancel) -> Result<String, PdmError> {
    let mut cmd = limited_command(run.path, run.cfg.cpu_cores);
    cmd.arg("--version").kill_on_drop(true);
    let fallback = "solidcraft-cli".to_string();
    match run_process(&mut cmd, Some(Duration::from_secs(30)), cancel).await {
        Err(e @ PdmError::Cancelled) => Err(e),
        Ok(ProcessRun::Output(out)) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            Ok(text
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .unwrap_or(fallback))
        }
        _ => Ok(fallback),
    }
}

/// Every linked file path of a drawing, resolved.
fn resolve_all(drawing: &DrawingEntry) -> Result<Vec<(String, Vec<String>)>, String> {
    drawing
        .sources
        .iter()
        .map(|source| {
            resolve_source(source)
                .map(|parts| (source.clone(), parts))
                .map_err(|reason| format!("source {source}: {reason}"))
        })
        .collect()
}

/// The path of a linked file: the target's folder with each part applied
/// (`..` goes one folder up). The path must stay inside the target's folder.
fn source_path(target_dir: &Path, root_dir: &Path, parts: &[String]) -> Result<PathBuf, String> {
    let mut path = target_dir.to_path_buf();
    for part in parts {
        if part == ".." {
            if !path.pop() {
                return Err("a linked file leaves the job folder".into());
            }
        } else {
            path.push(part);
        }
    }
    if path == root_dir || !path.starts_with(root_dir) {
        return Err("a linked file leaves the job folder".into());
    }
    Ok(path)
}

/// A file name that is safe in the job folder: characters other than ASCII
/// letters, digits, `.`, `-` and `_` become `_`.
fn safe_file_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if matches!(safe.as_str(), "" | "." | "..") {
        "drawing".to_string()
    } else {
        safe
    }
}

/// Write a file once, then make it read only.
async fn write_read_only(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::fs::write(path, data)
        .await
        .map_err(|e| e.to_string())?;
    let mut perms = tokio::fs::metadata(path)
        .await
        .map_err(|e| e.to_string())?
        .permissions();
    set_read_only(&mut perms);
    tokio::fs::set_permissions(path, perms)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(unix)]
fn set_read_only(perms: &mut std::fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o444);
}

#[cfg(not(unix))]
fn set_read_only(perms: &mut std::fs::Permissions) {
    perms.set_readonly(true);
}

/// A linked file may not be the drawing's own file. Staged at that path, it
/// would take the place of the drawing file, so the drawing fails instead.
fn check_not_target(path: &Path, target_file: &Path) -> Result<(), String> {
    if path == target_file {
        return Err("a source has the same path as the drawing file".into());
    }
    Ok(())
}

/// Put a linked file (a pinned version's blob) at `path`, once.
async fn stage_source(
    store: &Arc<BlobStore>,
    sha: &str,
    path: &Path,
    written: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    if written.contains(path) {
        return Ok(());
    }
    let data = store
        .get_by_sha(sha)
        .await
        .map_err(|e| format!("the linked file could not be read: {e}"))?;
    write_read_only(path, &data).await?;
    written.insert(path.to_path_buf());
    Ok(())
}

/// Run the CLI on a script and return its results array. A run that exits
/// with an error, or that goes past the limit, is a reason for the drawing.
async fn run_script(
    run: &CliRun<'_>,
    cancel: &mut Cancel,
    name: &str,
    script: &Value,
) -> Result<Value, String> {
    let script_path = run.work.join(format!("{name}.script.json"));
    let json_path = run.work.join(format!("{name}.results.json"));
    tokio::fs::write(&script_path, script.to_string())
        .await
        .map_err(|e| format!("the script was not written: {e}"))?;
    let mut cmd = limited_command(run.path, run.cfg.cpu_cores);
    cmd.arg("run")
        .arg(&script_path)
        .arg("--results")
        .arg("--json-out")
        .arg(&json_path)
        .kill_on_drop(true);
    let budget = run.cfg.drawing_pdf_timeout;
    let output = match run_process(&mut cmd, Some(budget), cancel).await {
        Ok(ProcessRun::Output(out)) => out,
        Ok(ProcessRun::TimedOut) => {
            return Err(format!(
                "solidcraft-cli run timed out after {} s",
                budget.as_secs()
            ));
        }
        Err(PdmError::Cancelled) => return Err("the job was ended".into()),
        Err(e) => return Err(format!("solidcraft-cli could not run: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let text = cap(stderr.trim(), 500);
        return Err(if text.is_empty() {
            format!("solidcraft-cli run failed ({})", output.status)
        } else {
            format!("solidcraft-cli run failed: {text}")
        });
    }
    let bytes = tokio::fs::read(&json_path)
        .await
        .map_err(|e| format!("the results were not written: {e}"))?;
    let results: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("the results are not JSON: {e}"))?;
    match failed_step(&results) {
        Some(reason) => Err(reason),
        None => Ok(results),
    }
}

/// The failed step of a results object, or none. The CLI writes
/// `{results, error: {step, command, error}}` when a step fails. The error
/// text is 500 characters at most.
fn failed_step(results: &Value) -> Option<String> {
    let error = results.as_object()?.get("error")?;
    let command = error
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("unknown command");
    let text = match error.get("error") {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    Some(format!("step {command} failed: {}", cap(&text, 500)))
}

/// One result of a results array.
fn result_at(results: &Value, index: usize) -> Result<Value, String> {
    results
        .get(index)
        .cloned()
        .ok_or_else(|| format!("the results have no step {index}"))
}

/// Read a drawing (run 1), then export it with the release text (run 2).
async fn export_drawing(
    run: &CliRun<'_>,
    cancel: &mut Cancel,
    tag: &str,
    target_path: &str,
    drawing: Option<&str>,
    text: &ReleaseText,
) -> Result<Exported, String> {
    let inspected = run_script(
        run,
        cancel,
        &format!("{tag}-inspect"),
        &inspect_script(target_path, drawing),
    )
    .await?;
    // The inspect and links results follow doc.open (and drawing.open).
    let base = if drawing.is_some() { 2 } else { 1 };
    let inspect = result_at(&inspected, base)?;
    let links = result_at(&inspected, base + 1)?;

    let out = run.work.join(format!("out-{tag}.pdf"));
    let out_text = out
        .to_str()
        .ok_or_else(|| "the job folder path is not UTF-8".to_string())?;
    let sheets = status_sheets(&inspect);
    let export = export_script(target_path, drawing, text, &sheets, out_text);
    run_script(run, cancel, &format!("{tag}-export"), &export).await?;

    let pdf = tokio::fs::read(&out)
        .await
        .map_err(|e| format!("the PDF was not written: {e}"))?;
    if pdf.is_empty() || !pdf.starts_with(b"%PDF") {
        return Err("the CLI wrote no PDF".into());
    }
    Ok(Exported {
        pdf,
        inspect,
        links,
    })
}

/// Make the PDF of one drawing and store it as a release output.
async fn export_and_store(
    job: &DrawingJob<'_>,
    run: &CliRun<'_>,
    cancel: &mut Cancel,
    p: &Pending,
    target_file: &Path,
    is_scdwg: bool,
) -> Result<(), String> {
    let target_path = target_file
        .to_str()
        .ok_or_else(|| "the job folder path is not UTF-8".to_string())?;
    let drawing = if is_scdwg {
        None
    } else {
        Some(p.drawing.id.as_str())
    };
    let text = release_text(
        &job.release.kind,
        &job.release.label,
        &job.target.part_number,
        &job.target.author_name,
        &job.release.released_by_name,
        job.release.released_at,
    );
    let exported = export_drawing(run, cancel, &p.tag, target_path, drawing, &text).await?;

    let (sha, size) = job
        .store
        .put_content_addressed_repairing(&exported.pdf)
        .await
        .map_err(|e| format!("the PDF was not stored: {e}"))?;
    let size_i64 = i64::try_from(size).map_err(|_| "the PDF is too large".to_string())?;
    pdm_db::upload_blob(job.pool, job.org_id, &sha, size_i64, &sha)
        .await
        .map_err(|e| format!("the PDF was not recorded: {e}"))?;
    let inputs = json!({
        "release": {
            "id": job.revision_id.to_string(),
            "label": text.label,
            "kind": job.release.kind,
            "date": text.date,
            "checker": text.checker,
            "designer": text.designer,
        },
        "drawing": {"id": p.drawing.id, "name": p.drawing.name},
        "target": {
            "item_id": job.target.item_id.to_string(),
            "version_id": job.target.version_id.to_string(),
            "filename": job.target.filename,
            "role": job.target.role,
        },
        "cells_set": cells_set(&exported.inspect),
        "status_cell": !status_sheets(&exported.inspect).is_empty(),
        "links_missing": missing_links(&exported.links),
        "sources": p.sources,
        "made_later": job.made_later,
    });
    pdm_db::create_release_drawing(
        job.pool,
        job.org_id,
        job.release.item_id,
        &sha,
        size_i64,
        job.target.version_id,
        job.revision_id,
        &p.drawing.id,
        job.generator,
        &inputs,
    )
    .await
    .map_err(|e| format!("the PDF was not recorded: {e}"))?;
    Ok(())
}

/// The first `max` characters of a text.
fn cap(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn zip_bytes(files: &[(&str, &str)]) -> Result<Vec<u8>, String> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in files {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .map_err(|e| e.to_string())?;
            std::io::Write::write_all(&mut writer, text.as_bytes()).map_err(|e| e.to_string())?;
        }
        let cursor = writer.finish().map_err(|e| e.to_string())?;
        Ok(cursor.into_inner())
    }

    fn sheet(id: &str, cells: &[(&str, bool)]) -> Value {
        let cells: Vec<Value> = cells
            .iter()
            .map(|(name, is_text)| {
                let kind = if *is_text {
                    json!({"text": "x"})
                } else {
                    json!({"image": {}})
                };
                json!({"name": name, "kind": kind})
            })
            .collect();
        json!({"id": id, "name": id, "title_block": {"cells": cells}})
    }

    #[test]
    fn plain_json_scdwg_gives_one_drawing() -> Result<(), String> {
        let text = r#"{"format":"solidcraft-drawing/1","id":"d1","name":"Plate",
            "sources":[{"path":"../Lib/bolt.sc"},{"id":"self"}]}"#;
        let drawings = read_drawings(text.as_bytes(), "Plate.SCDWG")?;
        assert_eq!(drawings.len(), 1);
        assert_eq!(drawings[0].id, "d1");
        assert_eq!(drawings[0].name, "Plate");
        assert_eq!(drawings[0].sources, ["../Lib/bolt.sc".to_string()]);
        Ok(())
    }

    #[test]
    fn zip_scdwg_reads_drawing_json() -> Result<(), String> {
        let zipped = zip_bytes(&[("drawing.json", r#"{"id":"z","name":"Zip","sources":[]}"#)])?;
        let drawings = read_drawings(&zipped, "plate.scdwg")?;
        assert_eq!(drawings.len(), 1);
        assert_eq!(drawings[0].id, "z");
        assert!(drawings[0].sources.is_empty());
        Ok(())
    }

    #[test]
    fn design_with_two_drawings_reads_both_in_name_order() -> Result<(), String> {
        let zipped = zip_bytes(&[
            ("design.json", "{}"),
            ("drawings/b.json", r#"{"id":"b","name":"Second"}"#),
            ("drawings/a.json", r#"{"id":"a","name":"First"}"#),
        ])?;
        let drawings = read_drawings(&zipped, "Assembly.SC")?;
        let ids: Vec<&str> = drawings.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        Ok(())
    }

    #[test]
    fn plain_json_design_reads_its_drawings() -> Result<(), String> {
        let text = r#"{"format":"solidcraft-design/1","drawings":[
            {"id":"d1","name":"Plate","sources":[{"path":"../Lib/bolt.sc"},{"id":"self"}]},
            {"id":"d2","name":"Cover","sources":[]}]}"#;
        let drawings = read_drawings(text.as_bytes(), "Frame.sc")?;
        assert_eq!(drawings.len(), 2);
        assert_eq!(drawings[0].id, "d1");
        assert_eq!(drawings[0].name, "Plate");
        assert_eq!(drawings[0].sources, ["../Lib/bolt.sc".to_string()]);
        assert_eq!(drawings[1].id, "d2");
        assert_eq!(drawings[1].name, "Cover");
        assert!(drawings[1].sources.is_empty());
        Ok(())
    }

    #[test]
    fn plain_json_design_with_no_drawings_gives_none() -> Result<(), String> {
        assert!(read_drawings(b"{\"format\":\"solidcraft-design/1\"}", "Frame.sc")?.is_empty());
        assert!(read_drawings(b"{\"drawings\":null}", "Frame.sc")?.is_empty());
        assert!(read_drawings(b"{\"drawings\":3}", "Frame.sc").is_err());
        Ok(())
    }

    #[test]
    fn other_extensions_and_empty_designs_give_no_drawings() -> Result<(), String> {
        assert!(read_drawings(b"anything", "part.step")?.is_empty());
        let zipped = zip_bytes(&[("design.json", "{}")])?;
        assert!(read_drawings(&zipped, "empty.sc")?.is_empty());
        Ok(())
    }

    #[test]
    fn bad_zip_and_bad_json_are_errors() {
        assert!(read_drawings(b"PK not really a zip", "x.sc").is_err());
        assert!(read_drawings(b"{not json", "x.scdwg").is_err());
        assert!(read_drawings(b"{\"format\":\"other/1\"}", "x.scdwg").is_err());
    }

    #[test]
    fn resolve_source_splits_and_keeps_leading_ups() -> Result<(), String> {
        assert_eq!(
            resolve_source("../Lib/bolt.sc")?,
            ["..".to_string(), "Lib".to_string(), "bolt.sc".to_string()]
        );
        assert_eq!(resolve_source("a/../b.sc")?, ["b.sc".to_string()]);
        assert_eq!(
            resolve_source(".\\a//b.sc")?,
            ["a".to_string(), "b.sc".to_string()]
        );
        assert_eq!(
            resolve_source("../../x.sc")?,
            ["..".to_string(), "..".to_string(), "x.sc".to_string()]
        );
        Ok(())
    }

    #[test]
    fn resolve_source_refuses_unsafe_paths() {
        for bad in [
            "",
            "/etc/x.sc",
            "\\share\\x.sc",
            "C:/x.sc",
            "a\0b.sc",
            ".",
            "./",
        ] {
            assert!(resolve_source(bad).is_err(), "accepted {bad:?}");
        }
        let too_far = format!("{}x.sc", "../".repeat(17));
        assert!(resolve_source(&too_far).is_err());
        let limit = format!("{}x.sc", "../".repeat(16));
        assert!(resolve_source(&limit).is_ok());
    }

    fn reference(version: u128, file: u128, filename: &str, sha: &str) -> pdm_db::ReferenceFile {
        pdm_db::ReferenceFile {
            version_id: Uuid::from_u128(version),
            file_id: Uuid::from_u128(file),
            filename: filename.to_string(),
            sha256: sha.to_string(),
        }
    }

    fn release_of(version: u128, file: u128, sha: &str) -> pdm_db::ReleaseDrawingContext {
        pdm_db::ReleaseDrawingContext {
            revision_id: Uuid::from_u128(90),
            item_id: Uuid::from_u128(91),
            version_id: Uuid::from_u128(version),
            label: "A".into(),
            kind: "production".into(),
            released_at: DateTime::<Utc>::default(),
            part_number: "P-1".into(),
            released_by_name: "Releaser".into(),
            version_sha256: sha.to_string(),
            file_id: Uuid::from_u128(file),
        }
    }

    #[test]
    fn match_source_finds_one_none_or_many() {
        let a = reference(1, 10, "Bolt.sc", "sha-a");
        let b = reference(2, 11, "bolt.SC", "sha-b");
        let c = reference(3, 12, "nut.sc", "sha-c");
        let parts = |s: &str| resolve_source(s).unwrap_or_default();
        assert_eq!(
            match_source(&parts("../Lib/nut.sc"), &[a.clone(), c.clone()]),
            SourceMatch::One(1)
        );
        assert_eq!(
            match_source(&parts("../Lib/gear.sc"), &[a.clone(), c.clone()]),
            SourceMatch::None
        );
        assert_eq!(match_source(&parts("bolt.sc"), &[a, b]), SourceMatch::Many);
    }

    #[test]
    fn staged_source_draws_the_released_version_of_an_older_one() {
        let release = release_of(5, 10, "sha-released");
        // An older version of the released part: the drawing draws the released version.
        let older = reference(4, 10, "plate.sc", "sha-older");
        assert_eq!(
            staged_source(&older, &release),
            (
                Uuid::from_u128(5),
                "sha-released".to_string(),
                Some(Uuid::from_u128(4)),
            )
        );
        // The released version itself: nothing is pinned away from it.
        let same = reference(5, 10, "plate.sc", "sha-released");
        assert_eq!(
            staged_source(&same, &release),
            (Uuid::from_u128(5), "sha-released".to_string(), None)
        );
        // Another file: the candidate itself.
        let other = reference(7, 12, "nut.sc", "sha-nut");
        assert_eq!(
            staged_source(&other, &release),
            (Uuid::from_u128(7), "sha-nut".to_string(), None)
        );
    }

    #[test]
    fn status_sheets_needs_a_text_document_status_cell() {
        let inspect = json!({"sheets": [
            sheet("s1", &[("document_status", true)]),
            sheet("s2", &[("document_status", false)]),
            sheet("s3", &[("revision", true)]),
        ]});
        assert_eq!(status_sheets(&inspect), ["s1".to_string()]);
        assert!(status_sheets(&json!({"sheets": [{"id": "s4"}]})).is_empty());
    }

    #[test]
    fn cells_set_is_sorted_and_unique() {
        let inspect = json!({"sheets": [
            sheet("s1", &[("revision", true), ("document_status", true)]),
            sheet("s2", &[("revision", true), ("drawn_by", true)]),
        ]});
        assert_eq!(
            cells_set(&inspect),
            ["document_status".to_string(), "revision".to_string()]
        );
    }

    #[test]
    fn missing_links_lists_absent_and_unreadable_files() {
        let links = json!({"links": [
            {"path": "a.sc", "found": true},
            {"path": "b.sc", "found": false},
            {"path": "c.sc", "found": null, "state": "unreadable"},
        ]});
        assert_eq!(
            missing_links(&links),
            ["b.sc".to_string(), "c.sc".to_string()]
        );
    }

    #[test]
    fn release_text_for_both_kinds() -> Result<(), String> {
        let at = Utc
            .with_ymd_and_hms(2026, 12, 26, 9, 30, 0)
            .single()
            .ok_or_else(|| "bad date".to_string())?;
        let production = release_text("production", "A", "PN-1", "Ann", "Bob", at);
        assert_eq!(production.status, "Released");
        assert_eq!(production.description, "Production release");
        assert_eq!(production.date, "2026-12-26");
        assert_eq!(production.part_number, "PN-1");

        let preliminary = release_text("preliminary", "B", "PN-1", "Ann", "Bob", at);
        assert_eq!(preliminary.status, "Preliminary");
        assert_eq!(preliminary.description, "Preliminary release");
        Ok(())
    }

    #[test]
    fn export_script_has_no_sheet_step_without_status_sheets() -> Result<(), String> {
        let at = Utc
            .with_ymd_and_hms(2026, 12, 26, 0, 0, 0)
            .single()
            .ok_or_else(|| "bad date".to_string())?;
        let text = release_text("production", "A", "PN-1", "Ann", "Bob", at);
        let script = export_script("plate.scdwg", None, &text, &[], "out.pdf");
        let steps = script.as_array().cloned().unwrap_or_default();
        assert!(steps.iter().all(|s| s["command"] != "drawing.sheet.set"));
        assert_eq!(
            steps.last().map(|s| s["command"].clone()),
            Some(json!("drawing.export"))
        );

        let with_status = export_script("plate.scdwg", None, &text, &["s1".to_string()], "out.pdf");
        let steps = with_status.as_array().cloned().unwrap_or_default();
        assert!(steps.iter().any(|s| s["command"] == "drawing.sheet.set"));
        Ok(())
    }

    #[test]
    fn source_path_stays_in_the_job_folder() -> Result<(), String> {
        let root = Path::new("/job/t0");
        let target_dir = Path::new("/job/t0/d0");
        let parts = resolve_source("../Lib/bolt.sc")?;
        assert_eq!(
            source_path(target_dir, root, &parts)?,
            PathBuf::from("/job/t0/Lib/bolt.sc")
        );
        let escape = resolve_source("../../../x.sc")?;
        assert!(source_path(target_dir, root, &escape).is_err());
        Ok(())
    }

    #[test]
    fn safe_file_name_keeps_extension_and_drops_odd_characters() {
        assert_eq!(safe_file_name("Plate 1 (rev).scdwg"), "Plate_1__rev_.scdwg");
        assert_eq!(safe_file_name(".."), "drawing");
    }

    #[test]
    fn a_source_on_the_drawing_file_path_is_refused() {
        let target = Path::new("/job/t0/d0/Plate.scdwg");
        assert_eq!(
            check_not_target(Path::new("/job/t0/d0/Plate.scdwg"), target),
            Err("a source has the same path as the drawing file".to_string())
        );
        assert!(check_not_target(Path::new("/job/t0/Lib/bolt.sc"), target).is_ok());
    }

    #[test]
    fn a_failed_step_in_the_results_is_an_error() {
        let failed = json!({
            "results": [],
            "error": {"step": 2, "command": "drawing.export", "error": "no sheet"}
        });
        assert_eq!(
            failed_step(&failed),
            Some("step drawing.export failed: no sheet".to_string())
        );
        let long = json!({"error": {"command": "drawing.open", "error": "x".repeat(600)}});
        assert_eq!(
            failed_step(&long),
            Some(format!("step drawing.open failed: {}", "x".repeat(500)))
        );
        assert!(failed_step(&json!([{"command": "doc.open"}])).is_none());
        assert!(failed_step(&json!({"results": []})).is_none());
    }
}
