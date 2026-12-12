//! An export connector through the workspace flows: a sidecar that names the export's SHA-256
//! makes a save complete, the sidecar's design is checked at check-in, the check-in note names the
//! program's version, a missing or stale sidecar asks the user, and each new version keeps the
//! design and the version as item properties.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::export::ExportConnector;
use pdm_agent_core::hash::sha256_bytes;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, Item, Lease, Link, MemoryServer, Server, Version};
use pdm_agent_core::store::DesignRecord;
use pdm_agent_core::workspace::{CheckIn, Workspace, WorkspaceError};
use std::path::{Path, PathBuf};

/// Neutral names on purpose: the agent must not depend on any program's field names.
const TOML: &str = r#"
[[connector]]
id = "cad-export"
kind = "export"
extensions = ["step", "stp"]
[connector.sidecar]
suffix = ".fusion.json"
format = "pdm-sidecar/1"
sha256_field = "file_sha256"
design_field = "design_id"
version_field = "design_version"
"#;

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

fn p(text: &str) -> ProjectPath {
    ProjectPath::new(text).unwrap()
}

fn registry() -> Registry {
    let c = AgentConfig::from_toml(TOML).unwrap();
    Registry::new(vec![Box::new(ExportConnector::from_config(&c.connectors[0]))])
}

/// The sidecar of the export at `rel`, beside it.
fn sidecar_of(root: &Path, rel: &str) -> PathBuf {
    let file = p(rel).to_local(root);
    file.with_file_name(format!("{}.fusion.json", file.file_name().unwrap().to_string_lossy()))
}

/// A sidecar for `rel` that names `sha`, `design` and `version`.
fn write_sidecar_for(root: &Path, rel: &str, sha: &str, design: Option<&str>, version: u32) {
    let json = serde_json::json!({
        "format": "pdm-sidecar/1",
        "file_sha256": sha,
        "design_id": design,
        "design_version": version,
    });
    std::fs::write(sidecar_of(root, rel), json.to_string()).unwrap();
}

/// Write the export `rel` (clearing its read-only attribute first) and a matching sidecar.
fn write_export(root: &Path, rel: &str, bytes: &[u8], design: Option<&str>, version: u32) -> PathBuf {
    let file = p(rel).to_local(root);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    if file.exists() {
        pdm_agent_core::fsutil::set_read_only(&file, false).unwrap();
    }
    std::fs::write(&file, bytes).unwrap();
    write_sidecar_for(root, rel, &sha256_bytes(bytes), design, version);
    file
}

fn check_in_answering(ws: &mut Workspace, reg: &mut Registry, path: &ProjectPath, answer: bool, keep: bool) -> Result<CheckIn, WorkspaceError> {
    ws.check_in(path, reg, &mut |_, _| answer, keep)
}

#[test]
fn a_matching_sidecar_means_saved_and_names_the_version() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");

    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Stamped("D1".into()));
    ws.check_out(&path).unwrap();

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 4);
    let CheckIn::NewVersion(v) = ws.check_in(&path, &mut reg, &mut |_, _| panic!("no question expected"), true).unwrap() else {
        panic!("expected a new version");
    };
    assert_eq!(v.number, 2);
    assert_eq!(server.note(&v.id).as_deref(), Some("design_version: 4, from the sidecar file Desk.step.fusion.json"));
    assert!(ws.state().get(&path).unwrap().checked_out, "the record is still checked out");
}

#[test]
fn a_stale_or_missing_sidecar_asks_the_user() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    ws.check_out(&path).unwrap();

    // Changed content, and a sidecar that still names the old bytes.
    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 2);
    write_sidecar_for(root.path(), "Proj/Desk.step", &sha256_bytes(b"older"), Some("D1"), 1);
    let mut reason = String::new();
    let r = ws.check_in(&path, &mut reg, &mut |_, why| {
        reason = why.to_string();
        false
    }, true);
    let why = match r {
        Err(WorkspaceError::NotConfirmedSaved { why, .. }) => why,
        other => panic!("expected NotConfirmedSaved, got {other:?}"),
    };
    assert!(why.contains("is for other content"), "{why}");
    assert!(reason.contains("is for other content"), "the user was asked with the reason: {reason}");

    // No sidecar at all.
    std::fs::remove_file(sidecar_of(root.path(), "Proj/Desk.step")).unwrap();
    let why = match check_in_answering(&mut ws, &mut reg, &path, false, true) {
        Err(WorkspaceError::NotConfirmedSaved { why, .. }) => why,
        other => panic!("expected NotConfirmedSaved, got {other:?}"),
    };
    assert!(why.contains("no sidecar file"), "{why}");

    // Answered yes with no sidecar: the design check still refuses, because the base named a design.
    let r = check_in_answering(&mut ws, &mut reg, &path, true, true);
    assert!(matches!(&r, Err(WorkspaceError::OtherDesign { why, .. }) if why.contains("no sidecar file names its design")), "{r:?}");

    // With a sidecar that names this content and the same design, it checks in.
    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 3);
    let r = check_in_answering(&mut ws, &mut reg, &path, true, true);
    assert!(matches!(&r, Ok(CheckIn::NewVersion(v)) if v.number == 2), "{r:?}");
}

#[test]
fn another_design_is_refused_and_other_design_takes_it() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    let item = ws.state().get(&path).unwrap().item.clone();
    ws.check_out(&path).unwrap();

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D2"), 2);
    let err = check_in_answering(&mut ws, &mut reg, &path, true, true).unwrap_err();
    assert!(matches!(err, WorkspaceError::OtherDesign { .. }), "{err:?}");
    assert!(err.to_string().contains("another design (D2)"), "{err}");
    assert_eq!(server.item(&item).unwrap().current.number, 1, "nothing was checked in");

    ws.restamp_as_this_design(&path).unwrap();
    let CheckIn::NewVersion(v) = check_in_answering(&mut ws, &mut reg, &path, true, true).unwrap() else {
        panic!("expected a new version");
    };
    assert_eq!(v.number, 2);
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Stamped("D2".into()));
}

#[test]
fn no_sidecar_after_a_design_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    ws.check_out(&path).unwrap();

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 2);
    std::fs::remove_file(sidecar_of(root.path(), "Proj/Desk.step")).unwrap();
    let err = check_in_answering(&mut ws, &mut reg, &path, true, true).unwrap_err();
    assert!(matches!(err, WorkspaceError::OtherDesign { .. }), "{err:?}");
    assert!(err.to_string().contains("no sidecar file names its design"), "{err}");
}

#[test]
fn with_no_design_record_nothing_is_compared() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    // A STEP with no sidecar: its design is not known, so it is recorded as unknown.
    let file = path.to_local(root.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"v1").unwrap();
    ws.add(&path).unwrap();
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Unknown);
    ws.check_out(&path).unwrap();

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D9"), 2);
    let CheckIn::NewVersion(v) = check_in_answering(&mut ws, &mut reg, &path, true, false).unwrap() else {
        panic!("expected a new version");
    };
    assert_eq!(v.number, 2);
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Stamped("D9".into()));
}

#[test]
fn a_download_keeps_the_items_design() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    let lf = ws.state().get(&path).unwrap().clone();

    // Another computer checks in version 2. Its sidecar stays on that computer.
    let other = Holder { user: "engineer".into(), host: "PC2".into() };
    server.check_out(&lf.item, &other).unwrap();
    server.check_in(&lf.item, &lf.version, b"v2", &other, &[], false).unwrap();

    // The download leaves the local sidecar for version 1. The record keeps design D1.
    ws.get_latest(&path).unwrap();
    assert_eq!(std::fs::read(p("Proj/Desk.step").to_local(root.path())).unwrap(), b"v2");
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Stamped("D1".into()));

    // So a save of another design is still refused.
    ws.check_out(&path).unwrap();
    write_export(root.path(), "Proj/Desk.step", b"v3", Some("D2"), 1);
    let r = check_in_answering(&mut ws, &mut reg, &path, false, false);
    assert!(matches!(&r, Err(WorkspaceError::OtherDesign { why, .. }) if why.contains("another design (D2)")), "{r:?}");
}

#[test]
fn each_new_version_keeps_the_design_and_version_as_item_properties() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 3);
    let item = ws.add(&path).unwrap();
    let props = server.properties(&item.id).unwrap();
    assert_eq!(props.get("export.design_id"), Some(&serde_json::json!("D1")));
    assert_eq!(props.get("export.design_version"), Some(&serde_json::json!(3)));

    ws.check_out(&path).unwrap();
    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 4);
    check_in_answering(&mut ws, &mut reg, &path, false, true).unwrap();
    assert_eq!(server.properties(&item.id).unwrap().get("export.design_version"), Some(&serde_json::json!(4)));
    assert!(ws.take_warnings().is_empty());
}

#[test]
fn another_computer_reads_the_design_from_the_item() {
    let server = MemoryServer::new();
    let path = p("Proj/Desk.step");
    {
        let root = tempfile::tempdir().unwrap();
        let reg = registry();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_sidecars(reg.sidecars());
        write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
        ws.add(&path).unwrap();
    }

    // A second computer has no record and no sidecar of version 1.
    let root = tempfile::tempdir().unwrap();
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, Holder { user: "engineer".into(), host: "PC2".into() }).unwrap();
    ws.set_sidecars(reg.sidecars());
    ws.check_out(&path).unwrap();
    assert_eq!(ws.state().get(&path).unwrap().design, DesignRecord::Unknown);

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D2"), 1);
    let r = check_in_answering(&mut ws, &mut reg, &path, false, true);
    assert!(matches!(&r, Err(WorkspaceError::OtherDesign { why, .. }) if why.contains("another design (D2)")), "{r:?}");

    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 2);
    let r = check_in_answering(&mut ws, &mut reg, &path, false, true);
    assert!(matches!(&r, Ok(CheckIn::NewVersion(v)) if v.number == 2), "{r:?}");
}

/// The development server, but it keeps no item properties (the trait's default answers).
struct NoProperties(MemoryServer);

impl Server for NoProperties {
    fn item(&self, id: &str) -> pdm_agent_core::server::Result<Item> {
        self.0.item(id)
    }
    fn find(&self, path: &ProjectPath) -> pdm_agent_core::server::Result<Option<Item>> {
        self.0.find(path)
    }
    fn version_of(&self, item: &str, id: &str) -> pdm_agent_core::server::Result<Version> {
        self.0.version_of(item, id)
    }
    fn download(&self, version: &str) -> pdm_agent_core::server::Result<Vec<u8>> {
        self.0.download(version)
    }
    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> pdm_agent_core::server::Result<Item> {
        self.0.add(path, bytes, by, links)
    }
    fn check_out(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<Lease> {
        self.0.check_out(item, holder)
    }
    fn release(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<()> {
        self.0.release(item, holder)
    }
    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep: bool) -> pdm_agent_core::server::Result<Version> {
        self.0.check_in(item, base, bytes, holder, links, keep)
    }
    fn items(&self) -> pdm_agent_core::server::Result<Vec<Item>> {
        self.0.items()
    }
    fn versions(&self, item: &str) -> pdm_agent_core::server::Result<Vec<Version>> {
        self.0.versions(item)
    }
}

#[test]
fn a_server_without_properties_checks_in_with_a_warning() {
    let root = tempfile::tempdir().unwrap();
    let server = NoProperties(MemoryServer::new());
    let mut reg = registry();
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", Some("D1"), 1);
    ws.add(&path).unwrap();
    let warnings = ws.take_warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("Proj/Desk.step is version 1 in the PDM, but its item property export.design_id was not written"), "{warnings:?}");
    assert!(ws.take_warnings().is_empty(), "a warning is given once");

    ws.check_out(&path).unwrap();
    write_export(root.path(), "Proj/Desk.step", b"v2", Some("D1"), 2);
    let r = check_in_answering(&mut ws, &mut reg, &path, false, false);
    assert!(matches!(&r, Ok(CheckIn::NewVersion(v)) if v.number == 2), "{r:?}");
    assert!(ws.take_warnings().iter().any(|w| w.contains("version 2 in the PDM")));
}
