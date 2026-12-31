//! The plan of one file for an import (`Workspace::import_check`): each plan result, the linked
//! files an add would add first, and that the check changes nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::links::{DesignLinks, FileLink};
use pdm_agent_core::server::BomType;
use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server, ServerError};
use pdm_agent_core::store::State;
use pdm_agent_core::workspace::{FileCheck, Plan, Skip, Workspace, WorkspaceError, stops_run};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The connector that reads the links of `.lk` files: `links` holds one path each.
struct LkLinks;

impl DesignLinks for LkLinks {
    fn extensions(&self) -> Vec<String> {
        vec!["lk".into()]
    }

    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let links = v["links"].as_array().cloned().unwrap_or_default();
        Ok(links
            .iter()
            .filter_map(Value::as_str)
            .map(|path| FileLink { path: path.to_string(), from_drawing: false, count: 1, bom_type: BomType::Normal, unknown_bom_type: None })
            .collect())
    }
}

/// The bytes of a `.lk` file with these links.
fn lk(links: &[&str]) -> Vec<u8> {
    serde_json::json!({ "links": links }).to_string().into_bytes()
}

/// Says every file is open in its program.
struct AlwaysOpen;

impl LockConvention for AlwaysOpen {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, _: &Path) -> LockState {
        LockState::Held(LockInfo {
            user: "u".into(),
            host: "h".into(),
            app: "Designer".into(),
            opened: now_secs(),
            refreshed: now_secs(),
            stale_after: 180,
            pid: None,
        })
    }
}

/// Says only the design named `name` is open in its program.
struct NamedOpen(&'static str);

impl LockConvention for NamedOpen {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, lock_file: &Path) -> LockState {
        if lock_file.with_extension("lk").file_name().and_then(|n| n.to_str()) == Some(self.0) {
            LockState::Held(LockInfo {
                user: "u".into(),
                host: "h".into(),
                app: "Designer".into(),
                opened: now_secs(),
                refreshed: now_secs(),
                stale_after: 180,
                pid: None,
            })
        } else {
            LockState::Absent
        }
    }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

/// A server with one project, `Proj`.
fn server() -> MemoryServer {
    let s = MemoryServer::new();
    s.set_projects(&["Proj"]);
    s
}

/// A new empty root.
fn root() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Writes `bytes` at `path` under `dir`, making its folder. An old file goes first, because an
/// added file is read-only.
fn write(dir: &Path, path: &str, bytes: &[u8]) {
    let file = p(path).to_local(dir);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&file);
    std::fs::write(file, bytes).unwrap();
}

/// This root's workspace, with the link reader on.
fn ws<'s>(dir: &Path, server: &'s MemoryServer) -> Workspace<'s> {
    let mut ws = Workspace::open(dir, server, me()).unwrap();
    ws.set_design_links(vec![Arc::new(LkLinks)]);
    ws
}

fn check(ws: &Workspace, path: &str) -> FileCheck {
    ws.import_check(&p(path)).unwrap()
}

fn refuse(text: &str) -> Plan {
    Plan::Refuse(text.to_string())
}

#[test]
fn a_file_not_in_the_pdm_is_added() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/part.bin", b"one");
    let c = check(&ws(dir.path(), &s), "Proj/part.bin");
    assert_eq!(c.plan, Plan::Add);
    assert!(c.links.is_empty());
}

#[test]
fn same_bytes_with_a_record_are_skipped() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/part.bin", b"one");
    let mut w = ws(dir.path(), &s);
    let item = w.add(&p("Proj/part.bin")).unwrap();
    let c = check(&w, "Proj/part.bin");
    assert_eq!(c.plan, Plan::Skip(Skip::Same { item: item.id.clone(), number: 1, recorded: true }));
}

#[test]
fn same_bytes_with_no_record_are_skipped() {
    let s = server();
    let a = root();
    let b = root();
    write(a.path(), "Proj/part.bin", b"one");
    let item = ws(a.path(), &s).add(&p("Proj/part.bin")).unwrap();
    // The same bytes on another computer, which has no record of the file.
    write(b.path(), "Proj/part.bin", b"one");
    let w = ws(b.path(), &s);
    let c = check(&w, "Proj/part.bin");
    assert_eq!(c.plan, Plan::Skip(Skip::Same { item: item.id.clone(), number: 1, recorded: false }));
    assert!(w.state().get(&p("Proj/part.bin")).is_none());
}

#[test]
fn other_bytes_with_a_record_are_skipped_as_a_user_edit() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/part.bin", b"one");
    let mut w = ws(dir.path(), &s);
    let item = w.add(&p("Proj/part.bin")).unwrap();
    write(dir.path(), "Proj/part.bin", b"two");
    let c = check(&w, "Proj/part.bin");
    assert_eq!(c.plan, Plan::Skip(Skip::OtherBytes { item: item.id.clone(), number: 1 }));
}

#[test]
fn other_bytes_with_no_record_are_skipped() {
    let s = server();
    let a = root();
    let b = root();
    write(a.path(), "Proj/part.bin", b"one");
    let item = ws(a.path(), &s).add(&p("Proj/part.bin")).unwrap();
    write(b.path(), "Proj/part.bin", b"two");
    let c = check(&ws(b.path(), &s), "Proj/part.bin");
    assert_eq!(c.plan, Plan::Skip(Skip::OtherBytes { item: item.id.clone(), number: 1 }));
}

#[test]
fn a_missing_file_is_refused() {
    let s = server();
    let dir = root();
    let c = check(&ws(dir.path(), &s), "Proj/none.bin");
    assert_eq!(c.plan, refuse("the file is not on this computer"));
}

#[test]
fn an_empty_file_is_refused() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/empty.bin", b"");
    let c = check(&ws(dir.path(), &s), "Proj/empty.bin");
    assert_eq!(c.plan, refuse("the file is empty (0 bytes)"));
}

#[test]
fn a_file_in_a_project_that_is_not_on_the_server_is_refused() {
    let s = MemoryServer::new();
    s.set_projects(&["Other"]);
    let dir = root();
    write(dir.path(), "Proj/part.bin", b"one");
    let c = check(&ws(dir.path(), &s), "Proj/part.bin");
    let text = WorkspaceError::NoProject { path: p("Proj/part.bin"), project: "Proj".into() }.to_string();
    assert_eq!(c.plan, refuse(&text));
}

#[test]
fn a_file_in_the_local_root_is_refused() {
    let s = server();
    let dir = root();
    write(dir.path(), "loose.bin", b"one");
    let c = check(&ws(dir.path(), &s), "loose.bin");
    let text = WorkspaceError::NoProject { path: p("loose.bin"), project: "loose.bin".into() }.to_string();
    assert_eq!(c.plan, refuse(&text));
}

#[test]
fn a_path_the_server_refuses_is_refused() {
    let s = server();
    s.refuse_adds_containing("bad");
    let dir = root();
    write(dir.path(), "Proj/bad.bin", b"one");
    let c = check(&ws(dir.path(), &s), "Proj/bad.bin");
    let text = WorkspaceError::PathRefused { path: p("Proj/bad.bin"), why: "the test server refuses Proj/bad.bin".into() }.to_string();
    assert_eq!(c.plan, refuse(&text));
}

#[test]
fn an_open_file_is_refused() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/part.bin", b"one");
    let mut w = ws(dir.path(), &s);
    w.set_lock_conventions(vec![Arc::new(AlwaysOpen)]);
    let c = check(&w, "Proj/part.bin");
    match c.plan {
        Plan::Refuse(text) => assert!(text.starts_with("the file is open ("), "{text}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_link_to_an_open_design_is_refused() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/Lib/bolt.lk", &lk(&[]));
    write(dir.path(), "Proj/Job/asm.lk", &lk(&["../Lib/bolt.lk"]));
    let mut w = ws(dir.path(), &s);
    w.set_lock_conventions(vec![Arc::new(NamedOpen("bolt.lk"))]);
    let c = check(&w, "Proj/Job/asm.lk");
    assert_eq!(c.plan, refuse("it links a design that is open: Proj/Lib/bolt.lk"));
}

#[test]
fn a_link_to_a_changed_file_is_refused() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/Lib/bolt.lk", &lk(&[]));
    let mut w = ws(dir.path(), &s);
    w.add(&p("Proj/Lib/bolt.lk")).unwrap();
    write(dir.path(), "Proj/Lib/bolt.lk", &lk(&["../Lib/none.lk"]));
    write(dir.path(), "Proj/Job/asm.lk", &lk(&["../Lib/bolt.lk"]));
    let c = check(&w, "Proj/Job/asm.lk");
    assert_eq!(c.plan, refuse("it links files that are not ready (changed here or on the server): Proj/Lib/bolt.lk"));
}

#[test]
fn the_links_to_add_are_listed() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/Lib/bolt.lk", &lk(&[]));
    write(dir.path(), "Proj/Lib/nut.lk", &lk(&[]));
    write(dir.path(), "Proj/Job/asm.lk", &lk(&["../Lib/bolt.lk", "../Lib/nut.lk"]));
    let c = check(&ws(dir.path(), &s), "Proj/Job/asm.lk");
    assert_eq!(c.plan, Plan::Add);
    let mut links: Vec<String> = c.links.iter().map(ToString::to_string).collect();
    links.sort();
    assert_eq!(links, vec!["Proj/Lib/bolt.lk".to_string(), "Proj/Lib/nut.lk".to_string()]);
}

#[test]
fn the_check_changes_nothing() {
    let s = server();
    let dir = root();
    write(dir.path(), "Proj/done.bin", b"one");
    write(dir.path(), "Proj/edited.bin", b"two");
    write(dir.path(), "Proj/new.bin", b"three");
    write(dir.path(), "Proj/Lib/bolt.lk", &lk(&[]));
    write(dir.path(), "Proj/Job/asm.lk", &lk(&["../Lib/bolt.lk"]));
    let mut w = ws(dir.path(), &s);
    w.add(&p("Proj/done.bin")).unwrap();
    w.add(&p("Proj/edited.bin")).unwrap();
    write(dir.path(), "Proj/edited.bin", b"two, edited");

    let files = |d: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![d.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    };
    let items = |s: &MemoryServer| -> Vec<(String, Option<(String, u32)>)> {
        ["Proj/done.bin", "Proj/edited.bin", "Proj/new.bin", "Proj/Lib/bolt.lk", "Proj/Job/asm.lk"]
            .iter()
            .map(|path| (path.to_string(), s.find(&p(path)).unwrap().map(|i| (i.id, i.current.number))))
            .collect()
    };
    let state_before = std::fs::read(State::file_path(dir.path())).unwrap();
    let files_before = files(dir.path());
    let items_before = items(&s);

    for path in ["Proj/done.bin", "Proj/edited.bin", "Proj/new.bin", "Proj/Lib/bolt.lk", "Proj/Job/asm.lk", "Proj/none.bin"] {
        let _ = check(&w, path);
    }

    assert_eq!(std::fs::read(State::file_path(dir.path())).unwrap(), state_before);
    assert_eq!(files(dir.path()), files_before);
    assert_eq!(items(&s), items_before);
}

#[test]
fn an_add_that_failed_after_its_links_stops_the_run_when_the_server_is_lost() {
    let lost = WorkspaceError::Server(ServerError::Unavailable("down".into()));
    let after = |error: WorkspaceError| WorkspaceError::AfterAdding { path: p("Proj/asm.lk"), added: Vec::new(), error: Box::new(error) };
    assert!(stops_run(&after(lost)));
    assert!(stops_run(&after(WorkspaceError::Server(ServerError::SignInRefused))));
    assert!(!stops_run(&after(WorkspaceError::Server(ServerError::Other("one file".into())))));
}

#[test]
fn only_a_lost_server_or_a_refused_sign_in_stops_the_run() {
    assert!(stops_run(&WorkspaceError::Server(ServerError::Unavailable("down".into()))));
    assert!(stops_run(&WorkspaceError::Server(ServerError::SignInRefused)));
    assert!(!stops_run(&WorkspaceError::Server(ServerError::Other("one file".into()))));
    assert!(!stops_run(&WorkspaceError::NotInPdm(p("Proj/x.bin"))));
}
