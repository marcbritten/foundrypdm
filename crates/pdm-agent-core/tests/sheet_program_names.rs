//! The program name of a sheet job starts with its nest name. The nest name is the `name` in
//! `<sheet stem>.nest`, beside the sheet DXF the job was built from. A name that already
//! starts with it is kept. Any other job keeps the name as given.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, SheetJob, sheet_program_name};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use serde_json::json;
use std::path::Path;

const JOB: &str = "CAM/Sheets/Sheet 1/Sheet 1.camproj";
const SHEET: &str = "Project A/Nests/Sheet 1.dxf";

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn pe() -> Holder {
    Holder { user: "pe".into(), host: "PC3".into() }
}

/// The sidecar text for a nest named `name`.
fn sidecar(name: &str) -> String {
    json!({"nest": "N-42", "name": name, "sheet": 1, "thickness_mm": null, "material": null}).to_string()
}

/// A shop with the sheet DXF in place, the records saved, and the sidecar when `sidecar_text` is
/// given. `sheet_job` records the sheet job at [`JOB`].
fn bed(root: &Path, sheet_job: bool, sidecar_text: Option<&str>) {
    let dxf = p(SHEET).to_local(root);
    std::fs::create_dir_all(dxf.parent().unwrap()).unwrap();
    std::fs::write(&dxf, b"0\nSECTION\n").unwrap();
    if let Some(text) = sidecar_text {
        std::fs::write(dxf.with_file_name("Sheet 1.nest"), text).unwrap();
    }
    let mut records = CamRecords::default();
    if sheet_job {
        records.sheets.insert(
            p(JOB).key(),
            SheetJob {
                job: p(JOB),
                sheet: p(SHEET),
                sheet_sha256: "0".repeat(64),
                item: None,
                version: None,
                number: None,
                connector: "camcraft".into(),
                built: json!({}),
                at: 1_795_600_000,
                template: None,
                posts: Vec::new(),
                machines: Vec::new(),
            },
        );
    }
    records.save(root).unwrap();
}

/// The program name for a post of `job` with the name `given`.
fn name_for(root: &Path, server: &MemoryServer, job: &str, given: &str) -> Result<String, CamError> {
    let ws = Workspace::open(root, server, pe()).unwrap();
    sheet_program_name(&ws, &p(job), given)
}

#[test]
fn a_sheet_program_gets_the_nest_name_in_front() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, Some(&sidecar("PRJ-000001 1in")));
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "PRJ-000001 1in Sheet 1.sbp");
}

#[test]
fn a_name_that_starts_with_the_nest_name_is_kept_in_any_case() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, Some(&sidecar("PRJ-000001 1in")));
    assert_eq!(name_for(root.path(), &server, JOB, "PRJ-000001 1in Sheet 1.sbp").unwrap(), "PRJ-000001 1in Sheet 1.sbp");
    assert_eq!(name_for(root.path(), &server, JOB, "prj-000001 1IN Sheet 1.sbp").unwrap(), "prj-000001 1IN Sheet 1.sbp", "kept as given");
}

#[test]
fn a_job_with_no_sheet_record_keeps_its_name() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), false, Some(&sidecar("PRJ-000001 1in")));
    assert_eq!(name_for(root.path(), &server, "CAM/Parts/Box/Box.camproj", "Box.sbp").unwrap(), "Box.sbp");
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "Sheet 1.sbp", "the sheet record is missing, so the name is kept");
}

#[test]
fn a_sheet_job_with_no_sidecar_or_no_name_keeps_its_name() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, None);
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "Sheet 1.sbp", "no Sheet 1.nest beside the DXF");

    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, Some(&sidecar("   ")));
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "Sheet 1.sbp", "a blank nest name is no name");

    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, Some("{\"nest\": \"N-42\", \"sheet\": 1}"));
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "Sheet 1.sbp", "the sidecar has no name field");
}

#[test]
fn the_nest_name_comes_from_an_old_sidecar_too() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, None);
    std::fs::write(p(SHEET).to_local(root.path()).with_file_name("Sheet 1.nest.json"), sidecar("PRJ-000001 1in")).unwrap();
    assert_eq!(name_for(root.path(), &server, JOB, "Sheet 1.sbp").unwrap(), "PRJ-000001 1in Sheet 1.sbp");
}

#[test]
fn a_nest_name_that_cannot_be_in_a_program_name_is_refused_by_name() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    bed(root.path(), true, Some(&sidecar("Lobby/Tops")));
    match name_for(root.path(), &server, JOB, "Sheet 1.sbp") {
        Err(CamError::NotAllowed(why)) => assert!(why.contains("Lobby/Tops"), "the refusal names the nest: {why}"),
        other => panic!("want a refusal naming the nest, got {other:?}"),
    }
}
