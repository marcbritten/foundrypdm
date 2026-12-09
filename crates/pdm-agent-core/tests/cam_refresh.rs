//! A new piece version reaches the CAM job, with a fake CAM connector (2026-12-05). The CAM program
//! keeps its own copy of the model inside the job and never imports it again with no window. So a
//! refresh replaces the pinned copy and has the CAM program import it again. A post checks that the
//! job's own copy is the pinned version, and refuses a job that still holds another one.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, JobRefresh, post_job, push_to_cam, refresh_jobs, refresh_pinned};
use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus, Operation};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What the fake CAM program's job holds: the model it is linked to and that copy's SHA-256.
#[derive(Default)]
struct JobModel {
    linked: String,
    sha256: String,
}

/// A CAM program that keeps its own copy of the model in the job, as CamCraft does: the build
/// takes the pinned file's SHA-256, and only `cam_refresh_model` changes it.
struct KeepsItsCopy {
    info: ConnectorInfo,
    model: Arc<Mutex<JobModel>>,
    refreshes: bool,
    reports_models: bool,
    calls: Arc<Mutex<Vec<(Operation, Value)>>>,
}

impl Connector for KeepsItsCopy {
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
        self.calls.lock().unwrap().push((op, args.clone()));
        match op {
            Operation::CamBuildJob => {
                let model = args["model"].as_str().unwrap();
                std::fs::write(args["job"].as_str().unwrap(), b"a job").unwrap();
                *self.model.lock().unwrap() = JobModel { linked: model.to_string(), sha256: sha256_file(Path::new(model)).unwrap().0 };
                Ok(json!({"template": "test.camproj"}))
            }
            Operation::CamJobFiles => {
                let m = self.model.lock().unwrap();
                let mut files = json!({"posts": [], "machines": [], "problems": []});
                if self.reports_models {
                    files["models"] = json!([{"name": "Plate", "source": {"path": m.linked.replace('\\', "/"), "sha256": m.sha256}}]);
                }
                Ok(files)
            }
            Operation::CamRefreshModel => {
                let mut m = self.model.lock().unwrap();
                assert_eq!(Path::new(args["model"].as_str().unwrap()), Path::new(&m.linked), "the job's linked model is refreshed");
                let want = args["sha256"].as_str().unwrap().to_string();
                let from = m.sha256.clone();
                let refreshed = from != want;
                m.sha256 = want.clone();
                Ok(json!({"refreshed": refreshed, "model": "Plate", "from_sha256": from, "to_sha256": want}))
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

struct Bed {
    root: tempfile::TempDir,
    server: MemoryServer,
    model: Arc<Mutex<JobModel>>,
    calls: Arc<Mutex<Vec<(Operation, Value)>>>,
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

impl Bed {
    fn new() -> Bed {
        Bed { root: tempfile::tempdir().unwrap(), server: MemoryServer::new(), model: Arc::default(), calls: Arc::default() }
    }

    fn registry(&self, refreshes: bool, reports_models: bool) -> Registry {
        Registry::new(vec![Box::new(KeepsItsCopy {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            model: Arc::clone(&self.model),
            refreshes,
            reports_models,
            calls: Arc::clone(&self.calls),
        })])
    }

    fn called(&self, op: Operation) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(o, _)| *o == op).map(|(_, a)| a.clone()).collect()
    }

    /// The piece checked in, a job built from version 1: `(workspace, job, program)`.
    fn job(&self, reg: &mut Registry) -> (Workspace<'_>, ProjectPath, PathBuf) {
        let mut ws = Workspace::open(self.root.path(), &self.server, me()).unwrap();
        std::fs::create_dir_all(self.root.path().join("Project A")).unwrap();
        std::fs::write(ws.local_path(&p("Project A/Plate.sc")), b"plate v1").unwrap();
        ws.add(&p("Project A/Plate.sc")).unwrap();
        push_to_cam(&ws, reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
        let job = CamRecords::load(self.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].job.clone();
        (ws, job, self.root.path().join("Plate.sbp"))
    }

    /// The designer checks in version 2 on another computer.
    fn new_version(&self) {
        let item = self.server.find(&p("Project A/Plate.sc")).unwrap().unwrap();
        self.server.check_out(&item.id, &designer()).unwrap();
        self.server.check_in(&item.id, &item.current.id, b"plate v2, 30 mm thick", &designer(), &[], false).unwrap();
    }
}

fn v2_sha() -> String {
    pdm_agent_core::hash::sha256_bytes(b"plate v2, 30 mm thick")
}

#[test]
fn a_refresh_imports_the_new_version_into_the_job_and_then_it_posts() {
    let bed = Bed::new();
    let mut reg = bed.registry(true, true);
    let (ws, job, out) = bed.job(&mut reg);
    bed.new_version();

    let done: Vec<JobRefresh> = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].job, job);
    assert!(done[0].pinned && done[0].reimported && done[0].note.is_none(), "{done:?}");
    let asked = bed.called(Operation::CamRefreshModel);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["sha256"], v2_sha(), "the CAM program is told the pinned version's SHA-256");
    assert_eq!(asked[0]["job"].as_str().map(PathBuf::from), Some(job.to_local(bed.root.path())));
    let pinned = CamRecords::load(bed.root.path()).unwrap().jobs[&job.key()].clone();
    assert_eq!(pinned.number, 2);

    post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap();
    assert!(out.is_file());

    // A second refresh has nothing to do, and asks the CAM program nothing it would change.
    let again = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert!(again.iter().all(|r| !r.pinned && !r.reimported), "{again:?}");
}

#[test]
fn a_job_that_still_holds_the_old_model_is_not_posted() {
    let bed = Bed::new();
    let mut reg = bed.registry(true, true);
    let (ws, job, out) = bed.job(&mut reg);
    bed.new_version();

    // Only the pinned copy is replaced (as cam-refresh did before 2026-12-05). The job still holds
    // version 1, so a post would cut the old geometry.
    refresh_pinned(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    let e = post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap_err();
    assert!(matches!(e, CamError::ModelNotImported { .. }), "{e}");
    let text = e.to_string();
    assert!(text.contains("CAM/Project A/Plate/model/Plate.sc") && text.contains("version 2") && text.contains("cam-refresh"), "{text}");
    assert!(!out.exists(), "nothing was posted");
    assert!(bed.called(Operation::CamPost).is_empty());

    // The refresh imports it: the pinned copy was current already, the job's copy was not.
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert!(!done[0].pinned && done[0].reimported, "{done:?}");
    post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap();
}

#[test]
fn a_cam_program_that_cannot_import_again_is_reported_and_the_job_stays_refused() {
    let bed = Bed::new();
    let mut reg = bed.registry(false, true);
    let (ws, job, out) = bed.job(&mut reg);
    bed.new_version();

    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert!(done[0].pinned && !done[0].reimported, "{done:?}");
    let note = done[0].note.clone().unwrap_or_default();
    assert!(note.contains("cam_refresh_model") && note.contains("open the job"), "{note}");
    assert!(matches!(post_job(&ws, &mut reg, None, &job, &out, None, None), Err(CamError::ModelNotImported { .. })));
}

#[test]
fn a_job_whose_model_is_not_linked_to_its_pinned_copy_is_not_posted() {
    let bed = Bed::new();
    let mut reg = bed.registry(true, true);
    let (ws, job, out) = bed.job(&mut reg);
    // In a window, someone replaced the model with a file from Downloads.
    bed.model.lock().unwrap().linked = "C:/Users/someone/Downloads/Plate.stl".into();
    let e = post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap_err();
    assert!(matches!(e, CamError::ModelNotLinked { .. }), "{e}");
    assert!(e.to_string().contains("CAM/Project A/Plate/model/Plate.sc"), "{e}");
    assert!(!out.exists());
}

#[test]
fn a_connector_that_names_no_models_is_not_checked() {
    let bed = Bed::new();
    let mut reg = bed.registry(true, false);
    let (ws, job, out) = bed.job(&mut reg);
    post_job(&ws, &mut reg, None, &job, &out, None, None).unwrap();
    assert!(out.is_file());
}
