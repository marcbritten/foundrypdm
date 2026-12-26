//! `add` refuses a path that is a link (a file symlink, a junction or a path through a folder
//! link). A plain file is still added. The tests use the in-memory server and a plain file type.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::{Workspace, WorkspaceError};
use std::path::Path;

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn holder() -> Holder {
    Holder {
        user: "designer".into(),
        host: "PC1".into(),
    }
}

/// Writes `bytes` at `rel` under `root`, making its folder.
fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let file = p(rel).to_local(root);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// The text of the refusal, after `add` of `path` gives `Linked`. Panics on any other result.
fn linked_message(ws: &mut Workspace, path: &ProjectPath) -> String {
    match ws.add(path) {
        Err(e @ WorkspaceError::Linked { .. }) => e.to_string(),
        Err(e) => panic!("expected Linked, got {e}"),
        Ok(_) => panic!("expected Linked, but {path} was added"),
    }
}

#[cfg(unix)]
#[test]
fn a_file_symlink_under_the_root_is_refused_and_adds_no_item() {
    let root = tempfile::tempdir().unwrap();
    put(root.path(), "Lib/bolt.txt", b"bolt");
    let alias = p("Job/alias.txt").to_local(root.path());
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(p("Lib/bolt.txt").to_local(root.path()), &alias).unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let message = linked_message(&mut ws, &p("Job/alias.txt"));
    assert!(message.contains("Lib/bolt.txt"), "{message}");
    assert!(server.find(&p("Job/alias.txt")).unwrap().is_none());
    assert!(server.find(&p("Lib/bolt.txt")).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn a_path_through_a_folder_symlink_is_refused_and_names_the_real_path() {
    let root = tempfile::tempdir().unwrap();
    put(root.path(), "Proj/real/a.txt", b"a");
    let linkdir = p("Proj/linkdir").to_local(root.path());
    std::os::unix::fs::symlink(p("Proj/real").to_local(root.path()), &linkdir).unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let message = linked_message(&mut ws, &p("Proj/linkdir/a.txt"));
    assert!(message.contains("Proj/real/a.txt"), "{message}");
}

#[cfg(unix)]
#[test]
fn a_file_symlink_to_a_file_outside_the_root_is_refused_and_names_the_outside_path() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    put(outside.path(), "far.txt", b"far");
    let ext = p("Job/ext.txt").to_local(root.path());
    std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(outside.path().join("far.txt"), &ext).unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let message = linked_message(&mut ws, &p("Job/ext.txt"));
    let real = std::fs::canonicalize(outside.path().join("far.txt")).unwrap();
    assert!(message.contains(&real.display().to_string()), "{message}");
}

#[cfg(unix)]
#[test]
fn a_root_that_is_a_symlink_still_adds_a_plain_file() {
    let real = tempfile::tempdir().unwrap();
    let holder_dir = tempfile::tempdir().unwrap();
    let link_root = holder_dir.path().join("pdm");
    std::os::unix::fs::symlink(real.path(), &link_root).unwrap();
    put(&link_root, "Job/plain.txt", b"plain");
    let server = MemoryServer::new();
    let mut ws = Workspace::open(&link_root, &server, holder()).unwrap();
    ws.add(&p("Job/plain.txt")).unwrap();
    assert!(server.find(&p("Job/plain.txt")).unwrap().is_some());
}

#[test]
fn a_plain_file_is_added() {
    let root = tempfile::tempdir().unwrap();
    put(root.path(), "Job/plain.txt", b"plain");
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    ws.add(&p("Job/plain.txt")).unwrap();
    assert!(server.find(&p("Job/plain.txt")).unwrap().is_some());
}
