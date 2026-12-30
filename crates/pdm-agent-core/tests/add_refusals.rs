//! A refused add changes nothing on this computer: a file with no bytes, a project the server
//! does not have, a path the server refuses, and a file open in its program are refused before the
//! design stamp is written or the item is made. A design whose linked file is empty adds the
//! design, and says the linked file was not added.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::links::{DesignLinks, FileLink};
use pdm_agent_core::server::BomType;
use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, PathCheck, Server};
use pdm_agent_core::stamp::{DesignStamp, StampRead};
use pdm_agent_core::workspace::{Workspace, WorkspaceError};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const KEY: &str = "com.example.pdm-test";

/// `.dsg` files: the stamp is a first line `STAMP <id>`. Counts the writes.
struct Fake {
    writes: Arc<AtomicUsize>,
}

impl DesignStamp for Fake {
    fn extensions(&self) -> Vec<String> {
        vec!["dsg".into()]
    }
    fn read(&self, bytes: &[u8], key: &str) -> StampRead {
        assert_eq!(key, KEY);
        let text = String::from_utf8_lossy(bytes);
        match text
            .strip_prefix("STAMP ")
            .and_then(|r| r.split('\n').next())
        {
            Some(id) => StampRead::Stamped(id.to_string()),
            None => StampRead::NotStamped,
        }
    }
    fn write(&self, file: &Path, key: &str, id: &str) -> Result<(), String> {
        assert_eq!(key, KEY);
        self.writes.fetch_add(1, Ordering::SeqCst);
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        std::fs::write(file, format!("STAMP {id}\n{text}")).map_err(|e| e.to_string())
    }
}

/// Says every file is open in its program.
struct AllOpen;

impl LockConvention for AllOpen {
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
struct OnlyOpen(&'static str);

impl LockConvention for OnlyOpen {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, d: &Path) -> LockState {
        if d.with_extension("lk").file_name().and_then(|n| n.to_str()) == Some(self.0) {
            LockState::Held(LockInfo { user: "u".into(), host: "h".into(), app: "Designer".into(), opened: now_secs(), refreshed: now_secs(), stale_after: 180, pid: None })
        } else {
            LockState::Absent
        }
    }
}

/// The connector that reads the links of `.lk` files: `links` are components, one path each.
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
            .map(|path| FileLink {
                path: path.to_string(),
                from_drawing: false,
                count: 1,
                bom_type: BomType::Normal,
                unknown_bom_type: None,
            })
            .collect())
    }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder {
        user: "designer".into(),
        host: "PC1".into(),
    }
}

fn stamped(ws: &mut Workspace, writes: &Arc<AtomicUsize>) {
    ws.set_design_stamp(
        Some(KEY.into()),
        vec![Arc::new(Fake {
            writes: Arc::clone(writes),
        })],
    );
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> PathBuf {
    let f = p(path).to_local(root);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, bytes).unwrap();
    f
}

#[test]
fn a_file_whose_project_the_server_lacks_is_refused_before_any_change() {
    let (root, server, writes) = (
        tempfile::tempdir().unwrap(),
        MemoryServer::new(),
        Arc::new(AtomicUsize::new(0)),
    );
    server.set_projects(&["B"]);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    stamped(&mut ws, &writes);
    write(root.path(), "A/Plain.dsg", b"plain design");
    let e = ws.add(&p("A/Plain.dsg")).unwrap_err();
    assert!(
        matches!(&e, WorkspaceError::NoProject { project, .. } if project == "A"),
        "{e}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0, "no stamp is written");
    assert_eq!(
        std::fs::read(p("A/Plain.dsg").to_local(root.path())).unwrap(),
        b"plain design"
    );
    assert!(server.find(&p("A/Plain.dsg")).unwrap().is_none());
}

#[test]
fn a_file_in_the_local_root_says_so() {
    let (root, server, writes) = (
        tempfile::tempdir().unwrap(),
        MemoryServer::new(),
        Arc::new(AtomicUsize::new(0)),
    );
    server.set_projects(&["A"]);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    stamped(&mut ws, &writes);
    write(root.path(), "Loose.dsg", b"loose design");
    let e = ws.add(&p("Loose.dsg")).unwrap_err();
    assert!(matches!(&e, WorkspaceError::NoProject { .. }), "{e}");
    assert!(e.to_string().contains("the local root"), "{e}");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(server.find(&p("Loose.dsg")).unwrap().is_none());
}

#[test]
fn an_empty_file_is_refused_before_the_item_is_made() {
    let (root, server, writes) = (
        tempfile::tempdir().unwrap(),
        MemoryServer::new(),
        Arc::new(AtomicUsize::new(0)),
    );
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    stamped(&mut ws, &writes);
    write(root.path(), "A/Empty.dsg", b"");
    let e = ws.add(&p("A/Empty.dsg")).unwrap_err();
    assert!(matches!(&e, WorkspaceError::Empty(_)), "{e}");
    assert!(e.to_string().contains("0 bytes"), "{e}");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(
        server.find(&p("A/Empty.dsg")).unwrap().is_none(),
        "no item, no part number"
    );
}

#[test]
fn a_file_open_in_its_program_is_refused_with_no_stamp_key_too() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_lock_conventions(vec![Arc::new(AllOpen)]);
    write(root.path(), "A/Open.dsg", b"open in the program");
    assert!(matches!(
        ws.add(&p("A/Open.dsg")).unwrap_err(),
        WorkspaceError::OpenInProgram { .. }
    ));
    assert!(
        server.find(&p("A/Open.dsg")).unwrap().is_none(),
        "nothing was added"
    );
}

#[test]
fn an_open_assembly_with_no_stamp_key_is_refused_before_any_add() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_design_links(vec![Arc::new(LkLinks)]);
    ws.set_lock_conventions(vec![Arc::new(OnlyOpen("asm.lk"))]);
    write(root.path(), "Job/sub.lk", json!({ "links": [] }).to_string().as_bytes());
    write(root.path(), "Job/asm.lk", json!({ "links": ["sub.lk"] }).to_string().as_bytes());
    // No stamp key and no properties: the open check runs anyway.
    let e = ws.add(&p("Job/asm.lk")).unwrap_err();
    assert!(matches!(&e, WorkspaceError::OpenInProgram { path, .. } if path.as_str() == "Job/asm.lk"), "{e}");
    assert!(server.find(&p("Job/asm.lk")).unwrap().is_none(), "nothing was added");
    assert!(server.find(&p("Job/sub.lk")).unwrap().is_none(), "nothing was added");
}

#[test]
fn a_design_with_an_empty_linked_file_is_added_and_the_link_is_said_not_added() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.set_design_links(vec![Arc::new(LkLinks)]);
    write(root.path(), "A/Empty.dsg", b"");
    write(
        root.path(),
        "A/Design.lk",
        json!({ "links": ["Empty.dsg"] }).to_string().as_bytes(),
    );
    let added = ws.add_noting(&p("A/Design.lk")).unwrap();
    assert_eq!(added.item.path.as_str(), "A/Design.lk");
    assert!(
        server.find(&p("A/Empty.dsg")).unwrap().is_none(),
        "the empty file is not added"
    );
    assert!(
        added
            .references
            .unresolved
            .iter()
            .any(|(name, why)| name == "Empty.dsg" && why.contains("not added")),
        "{:?}",
        added.references.unresolved
    );
}

#[test]
fn path_check_answers_by_the_project_list() {
    let server = MemoryServer::new();
    assert_eq!(
        server.path_check(&p("Any/Part.sc")).unwrap(),
        PathCheck::Ok,
        "no list: every project exists"
    );
    server.set_projects(&["Parts"]);
    assert_eq!(
        server.path_check(&p("Parts/Bracket.sc")).unwrap(),
        PathCheck::Ok
    );
    assert_eq!(
        server.path_check(&p("parts/Bracket.sc")).unwrap(),
        PathCheck::Ok,
        "project names ignore case"
    );
    assert_eq!(
        server.path_check(&p("Other/Bracket.sc")).unwrap(),
        PathCheck::NoProject("Other".into())
    );
    assert!(
        server.find(&p("Other/Bracket.sc")).unwrap().is_none(),
        "a check changes nothing"
    );
}
