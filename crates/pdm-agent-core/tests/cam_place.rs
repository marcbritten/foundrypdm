//! The placement check of a CAM job's model (2026-12-12). The SolidCraft stand-in measures the bodies of
//! a design, and the agent gives the box around them to the CAM stand-in as `expect_bounds`. The CAM
//! stand-in refuses a model whose box is not that box, at "check model place", and saves no job. A design
//! that cannot be measured is built with a note, and a file that is not a design gets no check.
//! The stand-ins are those of cam_step.rs, plus the boxes and the CAM program's box.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, push_to_cam, refresh_jobs};
use pdm_agent_core::connector::{CHECK_PLACE_STEP, Connector, ConnectorError, ConnectorInfo, ConnectorStatus, IMPORT_MODEL_STEP, Operation};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::place::{BodyBox, BodyBoxes, Rebuilt};
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What the stand-ins do and record, shared by all connectors.
#[derive(Default)]
struct Shared {
    /// The model the job links to, and that file's SHA-256.
    linked: String,
    sha256: String,
    /// The CAM program refuses a `.sc` model at "import model".
    refuse_sc: bool,
    /// The bodies of the design, as the SolidCraft stand-in measures them.
    bodies: Vec<BodyBox>,
    /// The SolidCraft stand-in cannot measure the design: its words.
    measure_fail: Option<String>,
    /// What the design program said it rebuilt differently, if anything.
    rebuilt: Option<Rebuilt>,
    /// The box the CAM program's model has, when it is known.
    cam_bounds: Option<([f64; 3], [f64; 3])>,
    /// Calls of the CAM program: operation and arguments.
    calls: Vec<(Operation, Value)>,
    /// Exports made: source and target.
    exports: Vec<(PathBuf, PathBuf)>,
}

type State = Arc<Mutex<Shared>>;

/// The answer of the CAM stand-in when the model's box is not the design's box. None when it is, or
/// when the box of the CAM program's model is not known.
fn placement_error(s: &Shared, args: &Value) -> Option<ConnectorError> {
    let expect = args.get("expect_bounds")?.as_object()?;
    let (min, max) = s.cam_bounds?;
    let tol = expect["tolerance_mm"].as_f64().unwrap();
    let arr = |v: &Value| -> [f64; 3] { std::array::from_fn(|i| v[i].as_f64().unwrap()) };
    let (want_min, want_max) = (arr(&expect["min"]), arr(&expect["max"]));
    let off = (0..3).any(|i| (want_min[i] - min[i]).abs() > tol || (want_max[i] - max[i]).abs() > tol);
    off.then(|| ConnectorError::StepFailed {
        step: CHECK_PLACE_STEP.into(),
        error: "Error: the model Plate is not where the design puts it".into(),
    })
}

/// A CAM program that keeps its own copy of the model in the job, as CamCraft does.
struct Cam {
    info: ConnectorInfo,
    state: State,
}

impl Connector for Cam {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::CamBuildJob, Operation::CamJobFiles, Operation::CamPost, Operation::CamRefreshModel].into_iter().collect()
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
                let model = args["model"].as_str().unwrap().to_string();
                if model.ends_with(".sc") && s.refuse_sc {
                    // Written before the refusal, so the agent must remove it.
                    std::fs::write(job, b"a job").unwrap();
                    return Err(ConnectorError::StepFailed {
                        step: IMPORT_MODEL_STEP.into(),
                        error: "Error: import: Solidcraft design refused: native B-rep: portable B-rep: unsupported version".into(),
                    });
                }
                // A model that is not where the design puts it is refused before anything is saved.
                if let Some(e) = placement_error(&s, args) {
                    return Err(e);
                }
                std::fs::write(job, b"a job").unwrap();
                s.sha256 = sha256_file(Path::new(&model)).unwrap().0;
                s.linked = model;
                Ok(json!({"template": "test.camproj"}))
            }
            Operation::CamJobFiles => {
                let files = json!({"posts": [], "machines": [], "problems": [], "models": [{"name": "Plate", "source": {"path": s.linked.replace('\\', "/"), "sha256": s.sha256}}]});
                Ok(files)
            }
            Operation::CamRefreshModel => {
                let model = args["model"].as_str().unwrap().to_string();
                let linked = args["linked"].as_str().unwrap_or(&model).to_string();
                assert_eq!(Path::new(&linked), Path::new(&s.linked), "the job's linked model is refreshed");
                if model.ends_with(".sc") && s.refuse_sc {
                    return Err(ConnectorError::StepFailed {
                        step: IMPORT_MODEL_STEP.into(),
                        error: "Error: import: Solidcraft design refused: native B-rep: portable B-rep: unsupported version".into(),
                    });
                }
                if let Some(e) = placement_error(&s, args) {
                    return Err(e);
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

/// The SolidCraft connector: it exports to STEP and measures the bodies of a design.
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
    fn body_boxes(&self) -> Option<Arc<dyn BodyBoxes>> {
        Some(Arc::new(Measurer { state: Arc::clone(&self.state) }))
    }
    fn export(&mut self, source: &Path, target: &Path, format: &str) -> pdm_agent_core::connector::Result<()> {
        assert_eq!(format, "step");
        let mut s = self.state.lock().unwrap();
        s.exports.push((source.to_path_buf(), target.to_path_buf()));
        let mut bytes = b"STEP ".to_vec();
        bytes.extend_from_slice(&std::fs::read(source).unwrap());
        bytes.extend_from_slice(b" as ");
        bytes.extend_from_slice(target.file_name().unwrap().to_str().unwrap().as_bytes());
        std::fs::write(target, bytes).unwrap();
        Ok(())
    }
}

/// Measures the bodies that the shared state holds, for `.sc` designs.
struct Measurer {
    state: State,
}

impl BodyBoxes for Measurer {
    fn extensions(&self) -> Vec<String> {
        vec!["sc".into()]
    }
    fn measure(&self, _design: &Path) -> Result<Vec<BodyBox>, String> {
        let s = self.state.lock().unwrap();
        match &s.measure_fail {
            Some(why) => Err(why.clone()),
            None => Ok(s.bodies.clone()),
        }
    }
    fn measure_rebuilt(&self, design: &Path) -> (Result<Vec<BodyBox>, String>, Option<Rebuilt>) {
        let rebuilt = self.state.lock().unwrap().rebuilt.clone();
        (self.measure(design), rebuilt)
    }
}

/// The note that the stand-in gives for a rebuilt body or sketch.
const REBUILT_NOTE: &str = "SolidCraft rebuilt Plate.sc with another shape than the one saved in it. test note.";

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

fn body(name: &str, min: [f64; 3], max: [f64; 3]) -> BodyBox {
    BodyBox { name: name.into(), min, max }
}

impl Bed {
    fn new() -> Bed {
        Bed { root: tempfile::tempdir().unwrap(), server: MemoryServer::new(), state: Arc::default() }
    }

    /// The CAM program, and the SolidCraft connector when `solidcraft` is set.
    fn registry(&self, solidcraft: bool) -> Registry {
        let mut connectors: Vec<Box<dyn Connector>> = vec![Box::new(Cam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            state: Arc::clone(&self.state),
        })];
        if solidcraft {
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

/// The bodies of a 40 x 30 x 10 mm plate at the origin, and its box.
fn plate(bed: &Bed) {
    bed.set(|s| {
        s.bodies = vec![body("Plate", [0.0, 0.0, 0.0], [40.0, 30.0, 10.0])];
        s.cam_bounds = Some(([0.0, 0.0, 0.0], [40.0, 30.0, 10.0]));
    });
}

#[test]
fn the_build_gets_the_box_around_every_body() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.bodies = vec![body("Base", [0.0, 0.0, 0.0], [40.0, 30.0, 10.0]), body("Arm", [60.0, 0.0, 0.0], [100.0, 30.0, 10.0])];
        s.cam_bounds = Some(([0.0, 0.0, 0.0], [100.0, 30.0, 10.0]));
    });
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
    let builds = bed.calls(Operation::CamBuildJob);
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0]["expect_bounds"], json!({"min": [0.0, 0.0, 0.0], "max": [100.0, 30.0, 10.0], "tolerance_mm": 0.01}));
}

#[test]
fn a_missing_copy_is_refused_and_leaves_no_job() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.bodies = vec![body("Base", [0.0, 0.0, 0.0], [40.0, 30.0, 10.0]), body("Arm", [60.0, 0.0, 0.0], [100.0, 30.0, 10.0])];
        s.cam_bounds = Some(([0.0, 0.0, 0.0], [40.0, 30.0, 10.0]));
    });
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(e.to_string().contains("check model place"), "{e}");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists(), "no job file");
    let records = bed.records();
    assert!(records.jobs.is_empty(), "{:?}", records.jobs);
    assert!(records.outbox.is_empty(), "no queued record");
    assert_eq!(bed.exports(), 0, "no STEP copy was made");
}

#[test]
fn a_model_that_is_too_low_is_refused() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| {
        s.bodies = vec![body("Plate", [0.0, 0.0, 20.0], [40.0, 30.0, 30.0])];
        s.cam_bounds = Some(([0.0, 0.0, 0.0], [40.0, 30.0, 10.0]));
    });
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(e.to_string().contains("check model place"), "{e}");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists(), "no job file");
}

#[test]
fn the_step_copy_is_checked_too() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    bed.set(|s| s.refuse_sc = true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    assert!(push.step_copy.is_some(), "the STEP copy was used");
    let builds = bed.calls(Operation::CamBuildJob);
    assert_eq!(builds.len(), 2, "{builds:?}");
    assert!(builds[0]["expect_bounds"].is_object(), "{builds:?}");
    assert_eq!(builds[0]["expect_bounds"], builds[1]["expect_bounds"]);
}

#[test]
fn an_unmeasured_design_is_built_with_a_note() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    bed.set(|s| s.measure_fail = Some("solidcraft-cli eval stopped with exit code Some(1): a body could not be measured".into()));
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let builds = bed.calls(Operation::CamBuildJob);
    assert!(builds[0].get("expect_bounds").is_none(), "{builds:?}");
    let note = push.place_note.as_deref().unwrap_or("");
    assert!(note.contains("could not measure") && note.contains("exit code Some(1)"), "{note}");
    let records = bed.records();
    let built = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Built { .. })).unwrap();
    assert!(built.warnings.iter().any(|w| w.as_str() == note), "{:?}", built.warnings);
}

#[test]
fn a_piece_that_is_not_a_design_gets_no_check_and_no_note() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    let ws = open(&bed, "Project A/Cube.step", b"cube v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Cube.step"), None, None).unwrap();
    assert!(push.place_note.is_none());
    let builds = bed.calls(Operation::CamBuildJob);
    assert!(builds[0].get("expect_bounds").is_none(), "{builds:?}");
}

#[test]
fn a_refresh_that_the_cam_program_misplaces_keeps_the_old_job() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let job_file = bed.local("CAM/Project A/Plate/Plate.camproj");
    let before = std::fs::read(&job_file).unwrap();

    bed.new_version("Project A/Plate.sc", b"plate v2");
    bed.set(|s| s.cam_bounds = Some(([0.0, 0.0, 20.0], [40.0, 30.0, 30.0])));
    let exports = bed.exports();
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    let r = &done[0];
    assert!(!r.reimported, "{r:?}");
    let note = r.note.as_deref().unwrap_or("");
    assert!(note.contains("did not put version"), "{note}");
    let asked = bed.calls(Operation::CamRefreshModel);
    assert!(asked.last().unwrap()["expect_bounds"].is_object(), "{asked:?}");
    assert_eq!(bed.exports(), exports, "no export was made");
    assert_eq!(std::fs::read(&job_file).unwrap(), before, "the job file is as it was");
}

#[test]
fn an_unmeasured_new_version_is_imported_with_a_note_once() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    bed.new_version("Project A/Plate.sc", b"plate v2");
    bed.set(|s| s.measure_fail = Some("solidcraft-cli eval stopped with exit code Some(1)".into()));
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(r.reimported, "{r:?}");
    assert!(r.place_note.as_deref().is_some_and(|n| n.contains("could not measure")), "{r:?}");
    let asked = bed.calls(Operation::CamRefreshModel);
    assert!(asked.last().unwrap().get("expect_bounds").is_none(), "{asked:?}");

    // A second refresh imports nothing, so it gives no note.
    let again = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert!(!again[0].reimported && again[0].place_note.is_none(), "{:?}", again[0]);
}

#[test]
fn a_relink_to_step_is_checked_too() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    bed.new_version("Project A/Plate.sc", b"plate v2");
    bed.set(|s| s.refuse_sc = true);
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(r.pinned && r.reimported && r.step_copy.is_some(), "{r:?}");
    let relink = bed.calls(Operation::CamRefreshModel).into_iter().rev().find(|a| a.get("linked").is_some()).unwrap();
    assert!(relink["expect_bounds"].is_object(), "{relink}");
}

/// Sets what the design program rebuilt differently: a changed body or only a sketch, and the setting.
fn rebuilt(bed: &Bed, bodies: bool, refuse: bool) {
    bed.set(|s| s.rebuilt = Some(Rebuilt { note: REBUILT_NOTE.into(), bodies, refuse }));
}

#[test]
fn a_rebuilt_body_is_built_without_a_box_and_with_its_note() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    rebuilt(&bed, true, false);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let builds = bed.calls(Operation::CamBuildJob);
    assert!(builds[0].get("expect_bounds").is_none(), "{builds:?}");
    assert_eq!(push.rebuilt.as_deref(), Some(REBUILT_NOTE));
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
    let records = bed.records();
    let built = records.outbox.iter().map(|o| &o.record).find(|r| matches!(r.event, CamEvent::Built { .. })).unwrap();
    assert!(built.warnings.iter().any(|w| w.as_str() == REBUILT_NOTE), "{:?}", built.warnings);
}

#[test]
fn a_rebuilt_body_that_the_setting_refuses_builds_no_job() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    rebuilt(&bed, true, true);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap_err();
    assert!(matches!(&e, CamError::Rebuilt(note) if note == REBUILT_NOTE), "{e}");
    assert!(bed.calls(Operation::CamBuildJob).is_empty(), "no CAM build call");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists(), "no job file");
    assert!(!bed.local("CAM/Project A/Plate/model/Plate.sc").exists(), "no pinned copy");
    assert!(bed.records().jobs.is_empty());
}

#[test]
fn a_rebuilt_sketch_keeps_the_box_of_the_bodies() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    rebuilt(&bed, false, false);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let builds = bed.calls(Operation::CamBuildJob);
    assert_eq!(builds[0]["expect_bounds"], json!({"min": [0.0, 0.0, 0.0], "max": [40.0, 30.0, 10.0], "tolerance_mm": 0.01}));
    assert_eq!(push.rebuilt.as_deref(), Some(REBUILT_NOTE));
}

#[test]
fn a_refresh_to_a_rebuilt_body_that_the_setting_refuses_keeps_the_old_job() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    bed.new_version("Project A/Plate.sc", b"plate v2");
    rebuilt(&bed, true, true);
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(!r.reimported, "{r:?}");
    assert_eq!(r.note.as_deref(), Some(REBUILT_NOTE), "{r:?}");
    assert!(r.rebuilt.is_none(), "{r:?}");
    assert!(bed.calls(Operation::CamRefreshModel).is_empty(), "no refresh call");
}

#[test]
fn a_refresh_to_a_rebuilt_body_is_imported_without_a_box_and_with_its_note() {
    let bed = Bed::new();
    let mut reg = bed.registry(true);
    plate(&bed);
    let ws = open(&bed, "Project A/Plate.sc", b"plate v1");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();

    bed.new_version("Project A/Plate.sc", b"plate v2");
    rebuilt(&bed, true, false);
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let r = &done[0];
    assert!(r.reimported, "{r:?}");
    assert_eq!(r.rebuilt.as_deref(), Some(REBUILT_NOTE), "{r:?}");
    assert!(r.place_note.is_none(), "{r:?}");
    let asked = bed.calls(Operation::CamRefreshModel);
    assert!(asked.last().unwrap().get("expect_bounds").is_none(), "{asked:?}");
}
