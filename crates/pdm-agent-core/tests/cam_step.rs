//! A CAM program that refuses a `.sc` design at "import model" gets a STEP copy exported by the
//! SolidCraft connector (2026-12-09). The job links the STEP copy and keeps the pinned `.sc` beside it.
//! A refresh exports again for a new version, and a failed export changes no file and no record.
//! A refresh turns a refused `.sc` job into a STEP job.
//! The stand-ins: a CAM program that refuses `.sc` models and keeps its own copy of the model, and an
//! exporter that writes "STEP <design bytes> as <file name>".

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, post_job, push_to_cam, refresh_jobs, refresh_pinned};
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, IMPORT_MODEL_STEP, Operation};
use pdm_agent_core::fsutil::set_read_only;
use pdm_agent_core::hash::{sha256_bytes, sha256_file};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What the stand-ins do and record, shared by both connectors.
#[derive(Default)]
struct Shared {
    /// The model the job links to, and that file's SHA-256.
    linked: String,
    sha256: String,
    /// The CAM program refuses a `.sc` model at "import model".
    refuse_sc: bool,
    /// The CAM program refuses any model at "import model".
    refuse_all: bool,
    /// The CAM program fails at this step instead.
    fail_step: Option<String>,
    /// The exporter fails.
    export_fail: bool,
    /// The refresh fails: the job is open in a CAM window.
    refresh_fails: bool,
    /// A refresh that links another file than its model writes the job file, then fails.
    refuse_relink: bool,
    /// Calls of the CAM program: operation and arguments.
    calls: Vec<(Operation, Value)>,
    /// Exports made: source and target.
    exports: Vec<(PathBuf, PathBuf)>,
}

type State = Arc<Mutex<Shared>>;

/// A CAM program that keeps its own copy of the model in the job, as CamCraft does.
struct Cam {
    info: ConnectorInfo,
    state: State,
    reports_models: bool,
    refreshes: bool,
}

impl Connector for Cam {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        let mut ops: BTreeSet<Operation> = [Operation::CamBuildJob, Operation::CamJobFiles, Operation::CamPost].into_iter().collect();
        if self.refreshes {
            ops.insert(Operation::CamRefreshModel);
        }
        ops
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
        let mut s = self.state.lock().unwrap();
        s.calls.push((op, args.clone()));
        match op {
            Operation::CamBuildJob => {
                let job = args["job"].as_str().unwrap();
                if Path::new(job).exists() {
                    return Err(ConnectorError::Failed("already exists".into()));
                }
                // Written before the refusal, so a test shows that the agent removes it.
                std::fs::write(job, b"a job").unwrap();
                let model = args["model"].as_str().unwrap().to_string();
                if s.refuse_all || (model.ends_with(".sc") && s.refuse_sc) {
                    return Err(ConnectorError::StepFailed {
                        step: IMPORT_MODEL_STEP.into(),
                        error: "Error: import: Solidcraft design refused: native B-rep: portable B-rep: unsupported version".into(),
                    });
                }
                if let Some(step) = s.fail_step.clone() {
                    return Err(ConnectorError::StepFailed { step, error: "test: the step failed".into() });
                }
                s.sha256 = sha256_file(Path::new(&model)).unwrap().0;
                s.linked = model;
                Ok(json!({"template": "test.camproj"}))
            }
            Operation::CamJobFiles => {
                let mut files = json!({"posts": [], "machines": [], "problems": []});
                if self.reports_models {
                    files["models"] = json!([{"name": "Plate", "source": {"path": s.linked.replace('\\', "/"), "sha256": s.sha256}}]);
                }
                Ok(files)
            }
            Operation::CamRefreshModel => {
                let model = args["model"].as_str().unwrap().to_string();
                let linked = args["linked"].as_str().unwrap_or(&model).to_string();
                assert_eq!(Path::new(&linked), Path::new(&s.linked), "the job's linked model is refreshed");
                if s.refresh_fails {
                    return Err(ConnectorError::Failed("the job is open in a CAM window (test)".into()));
                }
                if s.refuse_all || (model.ends_with(".sc") && s.refuse_sc) {
                    return Err(ConnectorError::StepFailed {
                        step: IMPORT_MODEL_STEP.into(),
                        error: "Error: import: Solidcraft design refused: native B-rep: portable B-rep: unsupported version".into(),
                    });
                }
                if s.refuse_relink && linked != model {
                    std::fs::write(args["job"].as_str().unwrap(), b"changed by the CAM program").unwrap();
                    return Err(ConnectorError::Failed("test: the re-link failed".into()));
                }
                let want = args["sha256"].as_str().unwrap().to_string();
                let refreshed = s.sha256 != want || linked != model;
                s.sha256 = want;
                s.linked = model;
                Ok(json!({"refreshed": refreshed, "model": "Plate"}))
            }
            Operation::CamPost => {
                let out = args["out"].as_str().unwrap();
                std::fs::write(out, b"G0 X0 Y0").unwrap();
                Ok(json!({"posted": out}))
            }
            other => panic!("{other} wasn't expected"),
        }
    }
}

/// The SolidCraft connector as an exporter: it only exports to STEP.
struct Sc {
    info: ConnectorInfo,
    state: State,
}

impl Connector for Sc {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::Export].into_iter().collect()
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn export(&mut self, source: &Path, target: &Path, format: &str) -> pdm_agent_core::connector::Result<()> {
        assert_eq!(format, "step");
        let mut s = self.state.lock().unwrap();
        s.exports.push((source.to_path_buf(), target.to_path_buf()));
        if s.export_fail {
            return Err(ConnectorError::Failed("solidcraft-cli could not export (test)".into()));
        }
        let mut bytes = b"STEP ".to_vec();
        bytes.extend_from_slice(&std::fs::read(source).unwrap());
        bytes.extend_from_slice(b" as ");
        bytes.extend_from_slice(target.file_name().unwrap().to_str().unwrap().as_bytes());
        std::fs::write(target, bytes).unwrap();
        Ok(())
    }
}

struct Bed {
    root: tempfile::TempDir,
    server: MemoryServer,
    state: State,
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "pe".into(), host: "PC3".into() }
}

fn designer() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

/// A file that the stand-ins may write over: clears its read-only flag first.
fn make_writable(path: &Path) {
    set_read_only(path, false).unwrap();
}

impl Bed {
    fn new() -> Bed {
        Bed { root: tempfile::tempdir().unwrap(), server: MemoryServer::new(), state: Arc::default() }
    }

    /// The CAM program, and the SolidCraft connector as the exporter when `exporter` is set.
    fn registry(&self, exporter: bool) -> Registry {
        let mut connectors: Vec<Box<dyn Connector>> = vec![Box::new(Cam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            state: Arc::clone(&self.state),
            reports_models: true,
            refreshes: true,
        })];
        if exporter {
            connectors.push(Box::new(Sc {
                info: ConnectorInfo { id: "solidcraft".into(), kind: "test".into(), extensions: vec!["sc".into()] },
                state: Arc::clone(&self.state),
            }));
        }
        Registry::new(connectors)
    }

    fn set(&self, change: impl FnOnce(&mut Shared)) {
        change(&mut self.state.lock().unwrap());
    }

    fn calls(&self, op: Operation) -> Vec<Value> {
        self.state.lock().unwrap().calls.iter().filter(|(o, _)| *o == op).map(|(_, a)| a.clone()).collect()
    }

    fn exports(&self) -> usize {
        self.state.lock().unwrap().exports.len()
    }

    /// The designer checks in a new version of a piece.
    fn new_version(&self, piece: &str, bytes: &[u8]) {
        let item = self.server.find(&p(piece)).unwrap().unwrap();
        self.server.check_out(&item.id, &designer()).unwrap();
        self.server.check_in(&item.id, &item.current.id, bytes, &designer(), &[], false).unwrap();
    }

    /// The records of this bed's workspace.
    fn records(&self) -> CamRecords {
        CamRecords::load(self.root.path()).unwrap()
    }

    fn local(&self, path: &str) -> PathBuf {
        p(path).to_local(self.root.path())
    }
}

/// The workspace of a bed, with `piece` checked in as `bytes`.
fn open<'b>(bed: &'b Bed, piece: &str, bytes: &[u8]) -> Workspace<'b> {
    let mut ws = Workspace::open(bed.root.path(), &bed.server, me()).unwrap();
    let file = p(piece);
    std::fs::create_dir_all(file.to_local(bed.root.path()).parent().unwrap()).unwrap();
    std::fs::write(ws.local_path(&file), bytes).unwrap();
    ws.add(&file).unwrap();
    ws
}

/// The STEP copy of plate version 1, the job's `model`.
const STEP_V1: &[u8] = b"STEP plate v1 as Plate.step";

#[test]
fn a_refused_sc_import_gives_a_step_job() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    // The CAM program links the STEP copy, and the pinned `.sc` is kept beside it.
    assert!(push.model.ends_with("model/Plate.step"), "{:?}", push.model);
    let step = push.step_copy.as_ref().unwrap();
    assert!(step.refused.contains("unsupported version"), "{}", step.refused);
    assert!(step.note.contains("STEP copy") && step.note.contains("face names"), "{}", step.note);

    // The record links the STEP copy, pins the `.sc` and keeps the design's digest.
    let records = bed.records();
    let job = records.of_piece(&p("Project A/Plate.sc"))[0].clone();
    let step_file = p("CAM/Project A/Plate/model/Plate.step");
    assert_eq!(job.model, step_file);
    assert_eq!(job.model_sha256, sha256_file(&step_file.to_local(bed.root.path())).unwrap().0);
    assert_eq!(job.version_digest(), sha256_bytes(b"plate v1"));
    assert_eq!(job.pinned, Some(p("CAM/Project A/Plate/model/Plate.sc")));
    assert!(job.step_reason.as_deref().unwrap_or("").contains("unsupported version"));

    // The STEP file is read-only and holds the exported copy.
    assert!(std::fs::metadata(&push.model).unwrap().permissions().readonly());
    assert_eq!(std::fs::read(&push.model).unwrap(), STEP_V1);

    // The Built record carries the version digest and the note.
    let built = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Built { .. })).unwrap();
    assert_eq!(built.piece.as_ref().unwrap().sha256, sha256_bytes(b"plate v1"));
    assert!(built.warnings.contains(&step.note), "{:?}", built.warnings);

    // The temp folder is gone, the exporter ran once, and the build ran twice.
    let step_dir = bed.root.path().join(".pdm-agent").join("cam-step");
    assert!(std::fs::read_dir(&step_dir).map_or(true, |mut d| d.next().is_none()));
    assert_eq!(bed.exports(), 1);
    let builds = bed.calls(Operation::CamBuildJob);
    assert_eq!(builds.len(), 2);
    // The second build, which needs no job file left from the first, links the STEP file.
    assert_eq!(builds[1]["model"], json!(push.model.display().to_string()));
}

#[test]
fn another_failed_step_gives_no_step_copy() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.fail_step = Some("call add_operation".into()));
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(matches!(e, CamError::Connector(_)), "{e}");
    assert!(e.to_string().contains("the build stopped at call add_operation"), "{e}");
    assert_eq!(bed.exports(), 0);
    assert!(!p("CAM/Project A/Plate/model/Plate.step").to_local(bed.root.path()).exists());
    assert!(bed.records().jobs.is_empty());
}

#[test]
fn a_failed_export_gives_both_reasons() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.refuse_sc = true;
        s.export_fail = true;
    });
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(matches!(e, CamError::StepFallback { .. }), "{e}");
    let text = e.to_string();
    assert!(text.contains("unsupported version") && text.contains("could not export (test)"), "{text}");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists(), "no job file");
    assert!(!bed.local("CAM/Project A/Plate/model/Plate.step").exists(), "no STEP file");
    let records = bed.records();
    assert!(records.jobs.is_empty());
    assert!(records.outbox.is_empty());
}

#[test]
fn with_no_exporter_both_reasons_are_given() {
    let bed = Bed::new();
    let mut reg = bed.registry(false);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(matches!(e, CamError::StepFallback { .. }), "{e}");
    let text = e.to_string();
    assert!(text.contains("unsupported version") && text.contains("no connector here exports .sc files to STEP"), "{text}");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists());
}

#[test]
fn a_non_sc_piece_gets_no_step_copy() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_all = true);
    let ws = open(&bed, "Project A/Cube.obj", b"cube v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Cube.obj"), None, None).unwrap_err();
    assert!(matches!(e, CamError::Connector(_)), "{e}");
    assert!(e.to_string().contains("the build stopped at import model"), "{e}");
    assert_eq!(bed.exports(), 0);
}

#[test]
fn a_step_job_posts_and_refuses_a_replaced_copy() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let job = p("CAM/Project A/Plate/Plate.camproj");
    let out = bed.root.path().join("Plate.sbp");
    post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap();
    assert!(out.is_file());

    let records = bed.records();
    let posted = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Posted { .. })).unwrap();
    assert_eq!(posted.piece.as_ref().unwrap().sha256, sha256_bytes(b"plate v1"));
    assert!(posted.warnings.is_empty(), "{:?}", posted.warnings);

    // A STEP file replaced after the build is refused.
    make_writable(&push.model);
    std::fs::write(&push.model, b"some other part").unwrap();
    let e = post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap_err();
    assert!(matches!(e, CamError::ModelReplaced { .. }), "{e}");
}

#[test]
fn a_refresh_exports_again_and_sends_the_version_digest() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    // The CAM program could read the `.sc` now, but a STEP job stays a STEP job.
    bed.set(|s| s.refuse_sc = false);
    bed.new_version("Project A/Plate.sc", b"plate v2");
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(bed.exports(), 2);

    let records = bed.records();
    let job = records.of_piece(&p("Project A/Plate.sc"))[0].clone();
    let step_file = bed.local("CAM/Project A/Plate/model/Plate.step");
    let v2_step = b"STEP plate v2 as Plate.step";
    assert_eq!(job.model, p("CAM/Project A/Plate/model/Plate.step"));
    assert_eq!(job.version_digest(), sha256_bytes(b"plate v2"));
    assert_eq!(job.model_sha256, sha256_bytes(v2_step));
    assert_eq!(std::fs::read(&step_file).unwrap(), v2_step);
    assert_eq!(std::fs::read(bed.local("CAM/Project A/Plate/model/Plate.sc")).unwrap(), b"plate v2");

    // The CAM program was given the STEP file and its new digest.
    let asked = bed.calls(Operation::CamRefreshModel);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["model"], json!(step_file.display().to_string()));
    assert_eq!(asked[0]["sha256"], json!(job.model_sha256));

    // The Refreshed record carries the version digest and the note.
    let refreshed = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Refreshed { .. })).unwrap();
    assert_eq!(refreshed.piece.as_ref().unwrap().sha256, sha256_bytes(b"plate v2"));
    assert!(refreshed.warnings.iter().any(|w| w.contains("STEP copy") && w.contains("unsupported version")), "{:?}", refreshed.warnings);

    let out = bed.root.path().join("Plate.sbp");
    post_job(&ws, &mut reg, None, &job.job, &out, None, None).unwrap();
}

#[test]
fn a_failed_export_in_a_refresh_changes_nothing() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let before = bed.records();
    bed.set(|s| s.export_fail = true);
    bed.new_version("Project A/Plate.sc", b"plate v2");

    let e = refresh_pinned(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap_err();
    assert!(e.to_string().contains("keeps version 1"), "{e}");
    let after = bed.records();
    let job = after.of_piece(&p("Project A/Plate.sc"))[0].clone();
    assert_eq!((job.number, job.version_digest().to_string()), (1, sha256_bytes(b"plate v1")));
    assert_eq!(job.model_sha256, sha256_bytes(STEP_V1));
    assert_eq!(after.jobs, before.jobs);
    assert_eq!(after.outbox.len(), before.outbox.len());
    assert_eq!(std::fs::read(bed.local("CAM/Project A/Plate/model/Plate.sc")).unwrap(), b"plate v1");
    assert_eq!(std::fs::read(bed.local("CAM/Project A/Plate/model/Plate.step")).unwrap(), STEP_V1);
}

#[test]
fn a_replaced_step_copy_at_the_same_version_is_exported_again() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    let step_file = bed.local("CAM/Project A/Plate/model/Plate.step");
    make_writable(&step_file);
    std::fs::write(&step_file, b"some other part").unwrap();
    let changed = refresh_pinned(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(bed.exports(), 2);
    assert_eq!(std::fs::read(&step_file).unwrap(), STEP_V1);
}

#[test]
fn a_replaced_pinned_sc_is_written_again_with_no_export() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    let pinned = bed.local("CAM/Project A/Plate/model/Plate.sc");
    make_writable(&pinned);
    std::fs::write(&pinned, b"some other part").unwrap();
    let changed = refresh_pinned(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(std::fs::read(&pinned).unwrap(), b"plate v1");
    assert_eq!(bed.exports(), 1, "the STEP copy was not made again");
}

#[test]
fn an_old_record_loads_and_posts_as_before() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    // Turn the record into a format 6 record, as before the STEP fields existed.
    let file = bed.root.path().join(".pdm-agent").join("cam.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    doc["format"] = json!(6);
    for job in doc["jobs"].as_object_mut().unwrap().values_mut() {
        let job = job.as_object_mut().unwrap();
        job.remove("version_sha256");
        job.remove("pinned");
        job.remove("step_reason");
    }
    std::fs::write(&file, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let job = p("CAM/Project A/Plate/Plate.camproj");
    let out = bed.root.path().join("Plate.sbp");
    post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap();
    let records = bed.records();
    let posted = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Posted { .. })).unwrap();
    assert_eq!(posted.piece.as_ref().unwrap().sha256, sha256_bytes(b"plate v1"));
}

/// Push `Project A/Plate.sc` (v1) as a `.sc` job, then check in v2. The CAM program can read `.sc`.
fn sc_job_with_new_version(bed: &Bed) -> Workspace<'_> {
    let mut reg = bed.registry(true);
    let ws = open(bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    bed.new_version("Project A/Plate.sc", b"plate v2");
    ws
}

#[test]
fn a_sc_job_whose_new_version_is_refused_becomes_a_step_job() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    let r = &done[0];
    assert!(r.pinned && r.reimported && r.note.is_none(), "{r:?}");
    assert!(r.step_copy.as_deref().unwrap_or("").contains("STEP copy"), "{r:?}");

    let records = bed.records();
    let job = records.of_piece(&p("Project A/Plate.sc"))[0].clone();
    let step_file = bed.local("CAM/Project A/Plate/model/Plate.step");
    assert!(job.is_step());
    assert_eq!(job.model, p("CAM/Project A/Plate/model/Plate.step"));
    assert_eq!(job.pinned_copy(), &p("CAM/Project A/Plate/model/Plate.sc"));
    assert_eq!(job.version_digest(), sha256_bytes(b"plate v2"));
    assert_eq!(job.model_sha256, sha256_file(&step_file).unwrap().0);
    assert!(job.step_reason.as_deref().unwrap_or("").contains("unsupported version"));

    // The STEP file is read-only and holds the export of v2. The pinned `.sc` holds v2.
    assert_eq!(std::fs::read(&step_file).unwrap(), b"STEP plate v2 as Plate.step");
    assert!(std::fs::metadata(&step_file).unwrap().permissions().readonly());
    assert_eq!(std::fs::read(bed.local("CAM/Project A/Plate/model/Plate.sc")).unwrap(), b"plate v2");

    // The last refresh gave the STEP file and the `.sc` it is linked from.
    let asked = bed.calls(Operation::CamRefreshModel);
    let last = asked.last().unwrap();
    assert_eq!(last["model"], json!(step_file.display().to_string()));
    assert_eq!(last["linked"], json!(bed.local("CAM/Project A/Plate/model/Plate.sc").display().to_string()));

    // The last Refreshed record carries the STEP note and the version digest.
    let refreshed = records.outbox.iter().map(|o| &o.record).rfind(|r| matches!(r.event, CamEvent::Refreshed { .. })).unwrap();
    assert_eq!(refreshed.piece.as_ref().unwrap().sha256, sha256_bytes(b"plate v2"));
    assert!(refreshed.warnings.iter().any(|w| w.contains("STEP copy")), "{:?}", refreshed.warnings);

    let out = bed.root.path().join("Plate.sbp");
    post_job(&ws, &mut reg, None, &job.job, &out, None, None).unwrap();
}

#[test]
fn a_failed_export_in_the_refresh_leaves_the_sc_job_as_it_was() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.refuse_sc = true;
        s.export_fail = true;
    });
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(!r.reimported && r.step_copy.is_none(), "{r:?}");
    let note = r.note.as_deref().unwrap_or("");
    assert!(note.contains("unsupported version") && note.contains("The agent then tried a STEP copy of the design, and that failed too") && note.contains("could not export"), "{note}");

    let records = bed.records();
    let job = records.of_piece(&p("Project A/Plate.sc"))[0].clone();
    assert!(!job.is_step());
    assert_eq!(job.model, p("CAM/Project A/Plate/model/Plate.sc"));
    assert!(!bed.local("CAM/Project A/Plate/model/Plate.step").exists(), "no STEP file");
    assert!(!records.outbox.iter().any(|o| o.record.warnings.iter().any(|w| w.contains("STEP copy"))), "no STEP note is queued");
}

#[test]
fn a_failed_relink_leaves_the_job_file_and_no_step_copy() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.refuse_sc = true;
        s.refuse_relink = true;
    });
    let job_file = bed.local("CAM/Project A/Plate/Plate.camproj");
    let before = std::fs::read(&job_file).unwrap();
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(!r.reimported && r.step_copy.is_none(), "{r:?}");
    assert!(r.note.as_deref().unwrap_or("").contains("test: the re-link failed"), "{r:?}");
    assert_eq!(std::fs::read(&job_file).unwrap(), before, "the job file is as it was");
    assert!(!bed.local("CAM/Project A/Plate/model/Plate.step").exists(), "no STEP file");
    assert!(!bed.records().of_piece(&p("Project A/Plate.sc"))[0].is_step());
}

#[test]
fn another_failed_refresh_makes_no_step_copy() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut reg = bed.registry(true);
    let exports = bed.exports();
    bed.set(|s| {
        s.refuse_sc = true;
        s.refresh_fails = true;
    });
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(r.step_copy.is_none() && !r.reimported, "{r:?}");
    assert!(r.note.as_deref().unwrap_or("").contains("open in a CAM window"), "{r:?}");
    assert_eq!(bed.exports(), exports, "no export was made");
}

#[test]
fn a_second_refresh_turns_a_job_that_the_first_left_into_a_step_job() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.refuse_sc = true;
        s.export_fail = true;
    });
    let first = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert!(!first[0].reimported && first[0].step_copy.is_none(), "{first:?}");
    assert!(!bed.records().of_piece(&p("Project A/Plate.sc"))[0].is_step());

    bed.set(|s| s.export_fail = false);
    let second = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &second[0];
    assert!(!r.pinned && r.reimported && r.step_copy.is_some(), "{r:?}");
    let job = bed.records().of_piece(&p("Project A/Plate.sc"))[0].clone();
    assert!(job.is_step());
    assert_eq!(job.version_digest(), sha256_bytes(b"plate v2"));
}

#[test]
fn with_no_exporter_a_refused_refresh_gives_both_reasons() {
    let bed = Bed::new();
    let ws = sc_job_with_new_version(&bed);
    let mut bare = bed.registry(false);
    bed.set(|s| s.refuse_sc = true);
    let done = refresh_jobs(&ws, &mut bare, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(!r.reimported && r.step_copy.is_none(), "{r:?}");
    let note = r.note.as_deref().unwrap_or("");
    assert!(note.contains("unsupported version") && note.contains("no connector here exports .sc files to STEP"), "{note}");
}

#[test]
fn a_refused_import_into_a_step_job_says_it_could_not_import() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    assert!(bed.records().of_piece(&p("Project A/Plate.sc"))[0].is_step());

    bed.new_version("Project A/Plate.sc", b"plate v2");
    bed.set(|s| s.refuse_all = true);
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(!r.reimported && r.step_copy.is_none(), "{r:?}");
    let note = r.note.as_deref().unwrap_or("");
    assert!(note.contains("could not import version 2 of the design") && note.contains("unsupported version"), "{note}");
    assert!(!note.contains("build stopped"), "{note}");
}
