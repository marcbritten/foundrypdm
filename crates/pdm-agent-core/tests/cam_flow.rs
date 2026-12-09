//! Pushing a piece into CAM with a fake CAM connector: the pinned copy is the checked-in version,
//! never the working copy; a job is never built over; a new version refreshes the pinned copy.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, check_pinned, job_paths, push_to_cam, refresh_pinned};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus, Operation};
use pdm_agent_core::files::FilesConnector;
use pdm_agent_core::fsutil::{is_read_only, set_read_only};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A CAM program that "builds" a job by writing a small file, and remembers what it was given.
struct FakeCam {
    info: ConnectorInfo,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Connector for FakeCam {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::CamBuildJob].into_iter().collect()
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
        assert_eq!(op, Operation::CamBuildJob);
        self.calls.lock().unwrap().push(args.clone());
        let model = std::fs::read(args["model"].as_str().unwrap()).unwrap();
        std::fs::write(args["job"].as_str().unwrap(), format!("job on {} bytes", model.len())).unwrap();
        Ok(json!({"template": "test.camproj", "steps": 3}))
    }
}

fn holder() -> Holder {
    Holder { user: "pe".into(), host: "PC3".into() }
}
fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn setup() -> (tempfile::TempDir, MemoryServer, Registry, Arc<Mutex<Vec<Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let cam = FakeCam { info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] }, calls: Arc::clone(&calls) };
    let files = AgentConfig::from_toml("[[connector]]\nid = \"docs\"\nkind = \"files\"\nextensions = [\"pdf\"]\n").unwrap();
    let reg = Registry::new(vec![Box::new(FilesConnector::from_config(&files.connectors[0])), Box::new(cam)]);
    (tempfile::tempdir().unwrap(), MemoryServer::new(), reg, calls)
}

#[test]
fn job_folders_follow_the_piece_path() {
    let (job, model) = job_paths(&p("CAM"), &p("Project A/Bracket.sc"), "camproj").unwrap();
    assert_eq!((job.as_str(), model.as_str()), ("CAM/Project A/Bracket/Bracket.camproj", "CAM/Project A/Bracket/model/Bracket.sc"));
    let (other, _) = job_paths(&p("CAM"), &p("Project B/Bracket.sc"), "camproj").unwrap();
    assert_ne!(job, other, "same name, other folder, other job");
}

#[test]
fn the_pinned_copy_is_the_checked_in_version_not_the_working_copy() {
    let (root, server, mut reg, calls) = setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let bracket = p("Project A/Bracket.sc");
    std::fs::create_dir_all(root.path().join("Project A")).unwrap();
    std::fs::write(ws.local_path(&bracket), b"checked-in v1").unwrap();
    ws.add(&bracket).unwrap();
    // The designer is editing, unsaved to the PDM.
    ws.check_out(&bracket).unwrap();
    std::fs::write(ws.local_path(&bracket), b"work in progress").unwrap();

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &bracket, None, None).unwrap();
    assert_eq!(push.connector, "cam");
    assert_eq!(std::fs::read(&push.model).unwrap(), b"checked-in v1", "never the working copy");
    assert!(is_read_only(&push.model).unwrap());
    assert_eq!(std::fs::read_to_string(&push.job).unwrap(), "job on 13 bytes");
    assert_eq!(calls.lock().unwrap().len(), 1);
    let records = CamRecords::load(root.path()).unwrap();
    let rec = records.of_piece(&bracket)[0];
    assert_eq!((rec.number, rec.connector.as_str()), (1, "cam"));
    assert_eq!(rec.built["template"], "test.camproj");

    // Never built over.
    assert!(matches!(push_to_cam(&ws, &mut reg, &p("CAM"), &bracket, None, None), Err(CamError::JobExists(_))));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn a_new_version_refreshes_the_pinned_copy() {
    let (root, server, mut reg, _) = setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let plate = p("Plate.sc");
    std::fs::write(ws.local_path(&plate), b"v1").unwrap();
    ws.add(&plate).unwrap();
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &plate, None, None).unwrap();
    assert!(refresh_pinned(&ws, &mut reg, &plate).unwrap().is_empty(), "already current");

    // Version 2 is checked in (by the designer, here through the server directly).
    let item = server.find(&plate).unwrap().unwrap();
    server.check_out(&item.id, &holder()).unwrap();
    server.check_in(&item.id, &item.current.id, b"version two", &holder(), &[], false).unwrap();

    let changed = refresh_pinned(&ws, &mut reg, &plate).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(std::fs::read(&push.model).unwrap(), b"version two");
    assert!(is_read_only(&push.model).unwrap());
    assert_eq!(CamRecords::load(root.path()).unwrap().of_piece(&plate)[0].number, 2);
}

#[test]
fn no_cam_connector_and_unknown_pieces_are_named() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let files = AgentConfig::from_toml("[[connector]]\nid = \"docs\"\nkind = \"files\"\nextensions = [\"pdf\"]\n").unwrap();
    let mut reg = Registry::new(vec![Box::new(FilesConnector::from_config(&files.connectors[0]))]);
    assert!(matches!(push_to_cam(&ws, &mut reg, &p("CAM"), &p("Nope.sc"), None, None), Err(CamError::NotInPdm(_))));
    server.add(&p("Real.sc"), b"x", &holder(), &[]).unwrap();
    assert!(matches!(push_to_cam(&ws, &mut reg, &p("CAM"), &p("Real.sc"), None, None), Err(CamError::NoCamConnector(_))));
    let _ = set_read_only(Path::new("unused"), false);
}

/// A file slid into the job folder in place of the pinned model (or the model edited, or gone) is
/// refused before posting; re-pinning makes the job usable again.
#[test]
fn a_replaced_pinned_model_is_refused_until_re_pinned() {
    let (root, server, mut reg, _) = setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let plate = p("Plate.sc");
    std::fs::write(ws.local_path(&plate), b"v1").unwrap();
    ws.add(&plate).unwrap();
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &plate, None, None).unwrap();
    let (job, _) = job_paths(&p("CAM"), &plate, "camproj").unwrap();
    check_pinned(root.path(), &job).unwrap();
    // A job the agent has no record of can't be checked, and passes.
    check_pinned(root.path(), &p("CAM/Other/Other.camproj")).unwrap();

    set_read_only(&push.model, false).unwrap();
    std::fs::write(&push.model, b"some other part").unwrap();
    let e = check_pinned(root.path(), &job).err().unwrap();
    assert!(matches!(&e, CamError::ModelReplaced { number: 1, .. }), "{e}");
    assert!(e.to_string().contains("cam-refresh"), "{e}");
    // Re-pinning with no new version puts the pinned version back.
    assert_eq!(refresh_pinned(&ws, &mut reg, &plate).unwrap(), std::slice::from_ref(&job));
    assert_eq!(std::fs::read(&push.model).unwrap(), b"v1");
    check_pinned(root.path(), &job).unwrap();

    set_read_only(&push.model, false).unwrap();
    std::fs::remove_file(&push.model).unwrap();
    assert!(matches!(check_pinned(root.path(), &job), Err(CamError::ModelReplaced { .. })));

    // Re-pinning to version 2 puts the checked-in model back.
    let item = server.find(&plate).unwrap().unwrap();
    server.check_out(&item.id, &holder()).unwrap();
    server.check_in(&item.id, &item.current.id, b"version two", &holder(), &[], false).unwrap();
    refresh_pinned(&ws, &mut reg, &plate).unwrap();
    check_pinned(root.path(), &job).unwrap();
}
