//! The automatic check-in of export files: a complete save is checked in on its own, a new export
//! is added and checked out, and a file that is not ready, or not this user's to check in, waits or
//! is skipped with the reason.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::export::{AutoCheckIn, DueExport, ExportConnector, PendingExports, auto_check_in};
use pdm_agent_core::hash::sha256_bytes;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn toml(auto_checkin: bool) -> String {
    format!(
        r#"
[[connector]]
id = "cad-export"
kind = "export"
extensions = ["step", "stp"]
auto_checkin = {auto_checkin}
[connector.sidecar]
suffix = ".fusion.json"
format = "pdm-sidecar/1"
sha256_field = "file_sha256"
design_field = "design_id"
version_field = "design_version"
"#
    )
}

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

fn other() -> Holder {
    Holder { user: "engineer".into(), host: "PC2".into() }
}

fn p(text: &str) -> ProjectPath {
    ProjectPath::new(text).unwrap()
}

fn registry(auto_checkin: bool) -> Registry {
    let c = AgentConfig::from_toml(&toml(auto_checkin)).unwrap();
    Registry::new(vec![Box::new(ExportConnector::from_config(&c.connectors[0]))])
}

fn sidecar_of(file: &Path) -> PathBuf {
    file.with_file_name(format!("{}.fusion.json", file.file_name().unwrap().to_string_lossy()))
}

/// A sidecar beside `file` that names `sha`, with a design and a program version.
fn write_sidecar(file: &Path, sha: &str, version: u32) {
    let json = serde_json::json!({ "format": "pdm-sidecar/1", "file_sha256": sha, "design_id": "D1", "design_version": version });
    std::fs::write(sidecar_of(file), json.to_string()).unwrap();
}

/// Write the export at `rel` under `root` (clearing its read-only attribute first) with a matching sidecar.
fn write_export(root: &Path, rel: &str, bytes: &[u8], version: u32) -> PathBuf {
    let file = p(rel).to_local(root);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    if file.exists() {
        pdm_agent_core::fsutil::set_read_only(&file, false).unwrap();
    }
    std::fs::write(&file, bytes).unwrap();
    write_sidecar(&file, &sha256_bytes(bytes), version);
    file
}

fn is_writable(file: &Path) -> bool {
    !std::fs::metadata(file).unwrap().permissions().readonly()
}

#[test]
fn a_checked_out_export_is_checked_in_and_stays_checked_out() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", 1);
    ws.add(&path).unwrap();
    let item = ws.state().get(&path).unwrap().item.clone();
    ws.check_out(&path).unwrap();

    let file = write_export(root.path(), "Proj/Desk.step", b"v2", 4);
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v2"));
    assert_eq!(r, AutoCheckIn::CheckedIn { path: path.clone(), number: 2 });
    assert!(ws.state().get(&path).unwrap().checked_out, "still checked out to this user");
    assert!(is_writable(&file), "the file stays writable");
    let current = server.item(&item).unwrap().current;
    assert_eq!(current.number, 2);
    assert_eq!(server.note(&current.id).as_deref(), Some("design_version: 4, from the sidecar file Desk.step.fusion.json"));
}

#[test]
fn a_new_export_is_added_and_checked_out() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/New.step");
    let file = write_export(root.path(), "Proj/New.step", b"new", 1);

    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"new"));
    let AutoCheckIn::Added { path: added, item } = r else { panic!("expected Added, got {r:?}") };
    assert_eq!(added, path);
    assert!(ws.state().get(&path).unwrap().checked_out, "checked out to this user");
    assert!(is_writable(&file));
    let on_server = server.item(&item).unwrap();
    assert_eq!(on_server.path, path);
    assert_eq!(on_server.current.number, 1);
}

#[test]
fn an_export_without_the_check_out_is_skipped() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    write_export(root.path(), "Proj/Desk.step", b"v1", 1);
    ws.add(&path).unwrap();
    let item = ws.state().get(&path).unwrap().item.clone();

    let file = write_export(root.path(), "Proj/Desk.step", b"v2", 2);
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v2"));
    let AutoCheckIn::Skipped { why, .. } = r else { panic!("expected Skipped, got {r:?}") };
    assert!(why.contains("do not hold its check-out"), "{why}");
    assert_eq!(server.item(&item).unwrap().current.number, 1, "nothing was sent");
}

#[test]
fn a_file_the_agent_wrote_is_unchanged_and_not_reported() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Desk.step");
    let file = write_export(root.path(), "Proj/Desk.step", b"v1", 1);
    ws.add(&path).unwrap();
    // The sidecar is for a later export, as after a download of an older version.
    write_sidecar(&file, &sha256_bytes(b"v9"), 9);

    // Not checked out: the read-only copy of its version gives no notice.
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v1"));
    assert_eq!(r, AutoCheckIn::Unchanged(path.clone()));
    // Checked out: the same.
    ws.check_out(&path).unwrap();
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v1"));
    assert_eq!(r, AutoCheckIn::Unchanged(path.clone()));
    assert_eq!(server.find(&path).unwrap().unwrap().current.number, 1, "nothing was sent");
}

#[test]
fn an_export_in_the_pdm_with_no_record_here_is_skipped() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    server.add(&p("Proj/Desk.step"), b"v1", &other(), &[]).unwrap();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let file = write_export(root.path(), "Proj/Desk.step", b"v1", 1);

    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v1"));
    let AutoCheckIn::Skipped { why, .. } = r else { panic!("expected Skipped, got {r:?}") };
    assert!(why.contains("no record"), "{why}");
    assert!(ws.state().get(&p("Proj/Desk.step")).is_none(), "no record was made");
}

#[test]
fn not_ready_exports_wait() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(true);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let path = p("Proj/Late.step");

    // No sidecar yet.
    let file = p("Proj/Late.step").to_local(root.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"late").unwrap();
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"late"));
    assert!(matches!(&r, AutoCheckIn::Wait(why) if why.contains("no sidecar file")), "{r:?}");

    // A sidecar for other content.
    write_sidecar(&file, &sha256_bytes(b"older"), 1);
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"late"));
    assert!(matches!(&r, AutoCheckIn::Wait(why) if why.contains("is for other content")), "{r:?}");

    // The hash asked for is not the file's.
    write_sidecar(&file, &sha256_bytes(b"late"), 1);
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"something else"));
    assert!(matches!(&r, AutoCheckIn::Wait(why) if why.contains("changed again")), "{r:?}");

    assert!(server.find(&path).unwrap().is_none(), "nothing reached the server");
}

#[test]
fn a_connector_without_auto_checkin_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut reg = registry(false);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_sidecars(reg.sidecars());
    let file = write_export(root.path(), "Proj/Desk.step", b"v1", 1);
    let r = auto_check_in(&mut ws, &mut reg, &file, &sha256_bytes(b"v1"));
    assert!(matches!(r, AutoCheckIn::Ignored(_)), "{r:?}");
    assert!(server.find(&p("Proj/Desk.step")).unwrap().is_none());
}

#[test]
fn pending_exports_wait_for_quiet() {
    let t0 = Instant::now();
    let s = |n: u64| Duration::from_secs(n);
    let quiet = s(2);
    let a = PathBuf::from("Proj/a.step");
    let mut pending = PendingExports::default();
    assert!(pending.is_empty());

    pending.saved(a.clone(), "1".into(), t0);
    assert!(pending.due(t0 + s(1), quiet).is_empty());
    assert_eq!(pending.due(t0 + s(2), quiet), vec![DueExport { path: a.clone(), sha256: "1".into(), first: t0 }]);
    assert!(pending.is_empty());

    // A newer save restarts the wait.
    pending.saved(a.clone(), "1".into(), t0);
    pending.saved(a.clone(), "2".into(), t0 + s(1));
    assert!(pending.due(t0 + s(2), quiet).is_empty());
    let due = pending.due(t0 + s(3), quiet);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].sha256, "2");

    // A retry keeps the time the wait began.
    let b = PathBuf::from("Proj/b.step");
    pending.wait_again(DueExport { path: b.clone(), sha256: "3".into(), first: t0 }, t0 + s(10));
    let due = pending.due(t0 + s(12), quiet);
    assert_eq!(due, vec![DueExport { path: b.clone(), sha256: "3".into(), first: t0 }]);

    // A retry does not replace a newer save that is already waiting.
    let c = PathBuf::from("Proj/c.step");
    pending.saved(c.clone(), "new".into(), t0 + s(5));
    pending.wait_again(DueExport { path: c.clone(), sha256: "old".into(), first: t0 }, t0 + s(5));
    let due = pending.due(t0 + s(7), quiet);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].sha256, "new");

    // A removed file is no longer waited for.
    let d = PathBuf::from("Proj/d.step");
    pending.saved(d.clone(), "x".into(), t0);
    pending.removed(&d);
    assert!(pending.due(t0 + s(10), quiet).is_empty());
    assert!(pending.is_empty());
}
