//! The files a design links, sent as the references of each new version at add and check-in,
//! with a fake design type (`.lk`): its bytes are JSON with the links a file holds (`links`, the
//! components) and its drawing's sources (`sources`). A link to a recorded file goes as its
//! recorded version, a link to a file in the PDM goes as its version when the local bytes match,
//! a file that is not in the PDM is added first, and a file that cannot be sent is listed as
//! unresolved. An edit the user has not checked in refuses the add or check-in, and the step does
//! nothing with no reader or with a server that keeps no links.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::links::{DesignLinks, FileLink};
use pdm_agent_core::server::BomType;
use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::props::{Conflict, Side};
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, Link, LinkKind, MemoryServer, Server, Unresolved, collapse_links, collapse_links_typed, collapse_unresolved};
use pdm_agent_core::workspace::{CheckIn, CheckedIn, Workspace, WorkspaceError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The connector that reads the links of `.lk` files.
struct LkLinks;

impl DesignLinks for LkLinks {
    fn extensions(&self) -> Vec<String> {
        vec!["lk".into()]
    }

    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        // An entry is a path (one use), or an object with a path and a count.
        // An object entry may name a BOM type with `bom_type`. A word that is not one is unknown.
        let list = |key: &str| -> Vec<(String, u32, Option<String>)> {
            v.get(key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| match x {
                            Value::String(path) => Some((path.clone(), 1, None)),
                            Value::Object(o) => {
                                let path = o.get("path")?.as_str()?.to_string();
                                let count = o.get("count").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(1);
                                let word = o.get("bom_type").and_then(Value::as_str).map(str::to_string);
                                Some((path, count, word))
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut out: Vec<FileLink> = list("links")
            .into_iter()
            .map(|(path, count, word)| {
                let (bom_type, unknown_bom_type) = match word {
                    None => (BomType::Normal, None),
                    Some(w) => match BomType::parse(&w) {
                        Some(t) => (t, None),
                        None => (BomType::Normal, Some(w)),
                    },
                };
                FileLink { path, from_drawing: false, count, bom_type, unknown_bom_type }
            })
            .collect();
        out.extend(list("sources").into_iter().map(|(path, count, _)| FileLink { path, from_drawing: true, count, bom_type: BomType::Normal, unknown_bom_type: None }));
        Ok(out)
    }

    fn own_bodies(&self, bytes: &[u8]) -> Option<bool> {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        v.get("own_bodies")?.as_bool()
    }
}

/// The bytes of a `.lk` file with these links, drawing sources and body.
fn lk(links: &[&str], sources: &[&str], body: &str) -> Vec<u8> {
    json!({ "links": links, "sources": sources, "body": body }).to_string().into_bytes()
}

/// Says a file is open in a program while `open` is set, except the design named `not_open`.
struct OpenExcept(Arc<AtomicBool>, &'static str);

impl LockConvention for OpenExcept {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, d: &Path) -> LockState {
        if self.0.load(Ordering::SeqCst) && d.with_extension("lk").file_name().and_then(|n| n.to_str()) != Some(self.1) {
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

/// Says the file is open in a program while `open` is set, for any file.
struct Open(Arc<AtomicBool>);

impl LockConvention for Open {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, _: &Path) -> LockState {
        if self.0.load(Ordering::SeqCst) {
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

/// This computer's empty root and an empty server.
struct Lab {
    root: tempfile::TempDir,
    server: MemoryServer,
    open: Arc<AtomicBool>,
}

impl Lab {
    fn new() -> Lab {
        Lab { root: tempfile::tempdir().unwrap(), server: MemoryServer::new(), open: Arc::new(AtomicBool::new(false)) }
    }

    /// This root's workspace, with the link step on.
    fn ws(&self) -> Workspace<'_> {
        let mut ws = Workspace::open(self.root.path(), &self.server, me()).unwrap();
        ws.set_design_links(vec![Arc::new(LkLinks)]);
        ws.set_lock_conventions(vec![Arc::new(Open(Arc::clone(&self.open)))]);
        ws
    }

    /// This root's workspace, with no link reader.
    fn ws_plain(&self) -> Workspace<'_> {
        Workspace::open(self.root.path(), &self.server, me()).unwrap()
    }

    /// Writes `bytes` at `path` under this root.
    fn write(&self, path: &str, bytes: &[u8]) {
        write_under(self.root.path(), path, bytes);
    }

    fn item(&self, path: &str) -> pdm_agent_core::server::Item {
        self.server.find(&p(path)).unwrap().unwrap()
    }
}

/// Writes `bytes` at `path` under `root`, making its folder.
fn write_under(root: &Path, path: &str, bytes: &[u8]) {
    let file = p(path).to_local(root);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// A check-in of `path` with the step's own answers: it saves, and no property is in conflict.
fn check_in(ws: &mut Workspace<'_>, path: &str) -> Result<CheckedIn, WorkspaceError> {
    let mut reg = Registry::new(Vec::new());
    let mut choose = |_: &ProjectPath, _: &[Conflict]| -> Option<BTreeMap<String, Side>> { None };
    ws.check_in_choosing(&p(path), &mut reg, &mut |_, _| true, false, &mut choose)
}

/// The paths as text, in order.
fn texts(paths: &[ProjectPath]) -> Vec<String> {
    paths.iter().map(|x| x.as_str().to_string()).collect()
}

#[test]
fn a_check_in_sends_the_recorded_versions_it_links() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a"));
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    assert_eq!(added.references.sent, 1);

    ws.check_out(&p("Job/asm.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "b"));
    let out = check_in(&mut ws, "Job/asm.lk").unwrap();
    let CheckIn::NewVersion(version) = &out.result else { panic!("{:?}", out.result) };
    let bolt = lab.item("Lib/bolt.lk");
    assert_eq!(version.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
    assert_eq!(out.references.sent, 1);
}

#[test]
fn a_drawing_source_is_a_drawing_reference_and_a_part_wins() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    let bolt = lab.item("Lib/bolt.lk");

    lab.write("Job/drw.lk", &lk(&[], &["../Lib/bolt.lk"], "drawing"));
    ws.add_noting(&p("Job/drw.lk")).unwrap();
    let drw = lab.item("Job/drw.lk");
    assert_eq!(drw.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Drawing, bom_type: BomType::Normal }]);

    lab.write("Job/both.lk", &lk(&["../Lib/bolt.lk"], &["../Lib/bolt.lk"], "both"));
    ws.add_noting(&p("Job/both.lk")).unwrap();
    let both = lab.item("Job/both.lk");
    assert_eq!(both.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn a_linked_file_with_local_edits_refuses_the_check_in() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a"));
    ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");

    ws.check_out(&p("Lib/bolt.lk")).unwrap();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt changed"));
    ws.check_out(&p("Job/asm.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a changed"));

    let err = check_in(&mut ws, "Job/asm.lk").unwrap_err();
    match &err {
        WorkspaceError::LinkedNotReady { changed, open, .. } => {
            assert_eq!(texts(changed), vec!["Lib/bolt.lk".to_string()]);
            assert!(open.is_empty());
        }
        other => panic!("{other}"),
    }
    assert_eq!(lab.server.versions(&asm.id).unwrap().len(), 1);
}

#[test]
fn an_unchanged_check_in_refuses_nothing() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a"));
    ws.add_noting(&p("Job/asm.lk")).unwrap();

    ws.check_out(&p("Job/asm.lk")).unwrap();
    ws.check_out(&p("Lib/bolt.lk")).unwrap();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt changed"));

    let out = check_in(&mut ws, "Job/asm.lk").unwrap();
    assert_eq!(out.result, CheckIn::Unchanged);
    assert_eq!(out.references, Default::default());
}

#[test]
fn an_add_adds_the_linked_files_first() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/sub.lk", &lk(&["../Lib/bolt.lk"], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    assert_eq!(texts(&added.references.added), vec!["Job/sub.lk".to_string(), "Lib/bolt.lk".to_string()]);
    assert_eq!(added.references.sent, 1);

    let bolt = lab.item("Lib/bolt.lk");
    let sub = lab.item("Job/sub.lk");
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links, vec![Link { item: sub.id.clone(), version: sub.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
    assert_eq!(sub.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn link_plan_changes_nothing() {
    let lab = Lab::new();
    let ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/sub.lk", &lk(&["../Lib/bolt.lk"], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));

    let plan = ws.link_plan(&p("Job/asm.lk")).unwrap();
    assert_eq!(texts(&plan.files_to_add()), vec!["Job/sub.lk".to_string(), "Lib/bolt.lk".to_string()]);
    assert!(lab.server.find(&p("Job/asm.lk")).unwrap().is_none());
    assert!(lab.server.find(&p("Job/sub.lk")).unwrap().is_none());
    assert!(lab.server.find(&p("Lib/bolt.lk")).unwrap().is_none());
}

#[test]
fn links_outside_the_root_or_missing_are_unresolved() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Job/asm.lk", &lk(&["../../far.lk", "none.lk"], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    assert!(asm.current.links.is_empty());
    assert_eq!(asm.current.unresolved.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), vec!["../../far.lk", "none.lk"]);
    assert_eq!(
        added.references.unresolved,
        vec![
            ("../../far.lk".to_string(), "outside the PDM folder".to_string()),
            ("none.lk".to_string(), "missing here".to_string()),
        ]
    );
    let lines = added.references.lines();
    assert_eq!(lines.iter().filter(|l| l.contains("is not in the PDM")).count(), 2);
    assert!(lines.iter().any(|l| l == "../../far.lk is not in the PDM (outside the PDM folder)."));
    assert!(lines.iter().any(|l| l == "none.lk is not in the PDM (missing here)."));
}

#[test]
fn unresolved_names_follow_the_servers_rule() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    // 1201 bytes but 601 characters: the server takes it.
    let longer_in_bytes = format!("{}.lk", "é".repeat(600));
    assert!(longer_in_bytes.len() > 1024 && longer_in_bytes.chars().count() < 1024);
    // More than 1024 characters: the server does not take it, so it is left out.
    let too_long = format!("{}.lk", "x".repeat(1024));
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk", &longer_in_bytes, &too_long], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links.len(), 1, "the linked file in the PDM is still sent");
    assert_eq!(asm.current.unresolved.iter().map(|u| u.name.clone()).collect::<Vec<_>>(), vec![longer_in_bytes]);
    let lines = added.references.lines();
    assert_eq!(lines.iter().filter(|l| l.contains("longer than 1024 characters")).count(), 1, "{lines:?}");
}

#[test]
fn a_link_cycle_is_cut() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Job/a.lk", &lk(&["b.lk"], &[], "a"));
    lab.write("Job/b.lk", &lk(&["a.lk"], &[], "b"));

    let added = ws.add_noting(&p("Job/a.lk")).unwrap();
    assert_eq!(texts(&added.references.added), vec!["Job/b.lk".to_string()]);
    let b = lab.item("Job/b.lk");
    let a = lab.item("Job/a.lk");
    assert_eq!(b.current.unresolved.len(), 1);
    assert_eq!(b.current.unresolved[0].name, "a.lk");
    assert_eq!(a.current.links, vec![Link { item: b.id.clone(), version: b.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn a_link_to_itself_is_left_out() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Job/asm.lk", &lk(&["asm.lk"], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    assert!(asm.current.links.is_empty());
    assert!(asm.current.unresolved.is_empty());
    assert_eq!(added.references.sent, 0);
    assert!(added.references.added.is_empty());
}

#[test]
fn a_shared_child_is_added_once() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/sub.lk", &lk(&["../Lib/bolt.lk"], &[], "sub"));
    lab.write("Job/sub2.lk", &lk(&["../Lib/bolt.lk"], &[], "sub2"));
    // asm1 adds sub first, and sub adds the bolt; then asm1 links the bolt, which is in the PDM now.
    lab.write("Job/asm1.lk", &lk(&["sub.lk", "../Lib/bolt.lk"], &[], "asm1"));
    // asm2 links the bolt that is in the PDM, then its own sub2, which links the bolt too.
    lab.write("Job/asm2.lk", &lk(&["../Lib/bolt.lk", "sub2.lk"], &[], "asm2"));

    let first = ws.add_noting(&p("Job/asm1.lk")).unwrap();
    assert_eq!(texts(&first.references.added), vec!["Job/sub.lk".to_string(), "Lib/bolt.lk".to_string()]);
    assert!(first.references.unresolved.is_empty());
    let bolt = lab.item("Lib/bolt.lk");
    let sub = lab.item("Job/sub.lk");
    let asm1 = lab.item("Job/asm1.lk");
    assert_eq!(
        asm1.current.links,
        vec![
            Link { item: sub.id.clone(), version: sub.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal },
            Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal },
        ]
    );

    let second = ws.add_noting(&p("Job/asm2.lk")).unwrap();
    assert_eq!(texts(&second.references.added), vec!["Job/sub2.lk".to_string()]);
    assert!(second.references.unresolved.is_empty());
    let sub2 = lab.item("Job/sub2.lk");
    let asm2 = lab.item("Job/asm2.lk");
    assert_eq!(
        asm2.current.links,
        vec![
            Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal },
            Link { item: sub2.id.clone(), version: sub2.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal },
        ]
    );
    assert_eq!(sub2.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn an_open_file_to_add_refuses_the_add() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    ws.set_lock_conventions(vec![Arc::new(OpenExcept(Arc::clone(&lab.open), "asm.lk"))]);
    lab.write("Job/sub.lk", &lk(&[], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));

    lab.open.store(true, Ordering::SeqCst);
    let err = ws.add_noting(&p("Job/asm.lk")).err().unwrap();
    lab.open.store(false, Ordering::SeqCst);
    match &err {
        WorkspaceError::LinkedNotReady { open, .. } => assert_eq!(texts(open), vec!["Job/sub.lk".to_string()]),
        other => panic!("{other}"),
    }
    assert!(lab.server.find(&p("Job/asm.lk")).unwrap().is_none());
    assert!(lab.server.find(&p("Job/sub.lk")).unwrap().is_none());
}

#[test]
fn a_file_in_the_pdm_with_no_record_and_other_bytes_refuses() {
    let lab = Lab::new();
    // Another computer adds the bolt first.
    let other_root = tempfile::tempdir().unwrap();
    {
        let mut other = Workspace::open(other_root.path(), &lab.server, Holder { user: "designer".into(), host: "PC2".into() }).unwrap();
        write_under(other_root.path(), "Lib/bolt.lk", &lk(&[], &[], "bolt v1"));
        other.add_noting(&p("Lib/bolt.lk")).unwrap();
    }
    let bolt = lab.item("Lib/bolt.lk");

    lab.write("Lib/bolt.lk", &lk(&[], &[], "other bytes"));
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "asm"));
    let mut ws = lab.ws();
    let err = ws.add_noting(&p("Job/asm.lk")).err().unwrap();
    match &err {
        WorkspaceError::LinkedNotReady { changed, .. } => assert_eq!(texts(changed), vec!["Lib/bolt.lk".to_string()]),
        other => panic!("{other}"),
    }
    assert!(lab.server.find(&p("Job/asm.lk")).unwrap().is_none());

    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt v1"));
    ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn refused_references_make_no_version_and_drop_nothing() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a"));
    ws.add_noting(&p("Job/asm.lk")).unwrap();
    ws.check_out(&p("Job/asm.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "a changed"));

    lab.server.refuse_references(true);
    let err = check_in(&mut ws, "Job/asm.lk").err().unwrap();
    assert!(err.to_string().contains("refused"), "{err}");
    let asm = lab.item("Job/asm.lk");
    assert_eq!(lab.server.versions(&asm.id).unwrap().len(), 1, "no version is made");
    assert!(asm.lease.is_some(), "the file is still checked out here");

    lab.server.refuse_references(false);
    let out = check_in(&mut ws, "Job/asm.lk").unwrap();
    let CheckIn::NewVersion(version) = &out.result else { panic!("{:?}", out.result) };
    let bolt = lab.item("Lib/bolt.lk");
    assert_eq!(version.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn a_refused_add_makes_no_item_and_a_new_add_works() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "asm"));

    lab.server.refuse_references(true);
    assert!(ws.add_noting(&p("Job/asm.lk")).is_err());
    assert!(lab.server.find(&p("Job/asm.lk")).unwrap().is_none());

    lab.server.refuse_references(false);
    ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    let bolt = lab.item("Lib/bolt.lk");
    assert_eq!(asm.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
}

#[test]
fn a_failed_add_after_linked_adds_names_them() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "asm"));
    // The server refuses the references after bolt is added. (A refused path is now refused
    // before anything is added, so it would not reach the add of bolt.)
    lab.server.refuse_references(true);

    let err = ws.add_noting(&p("Job/asm.lk")).err().unwrap();
    match &err {
        WorkspaceError::AfterAdding { added, .. } => assert_eq!(texts(added), vec!["Lib/bolt.lk".to_string()]),
        other => panic!("{other}"),
    }
    assert!(err.to_string().contains("The agent had added Lib/bolt.lk to the PDM first"));
    lab.item("Lib/bolt.lk");
}

#[test]
fn with_no_reader_or_no_links_kept_nothing_runs() {
    let lab = Lab::new();
    // No reader: the add sends no references, and an edited linked file refuses nothing.
    {
        let mut ws = lab.ws_plain();
        lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
        ws.add_noting(&p("Lib/bolt.lk")).unwrap();
        ws.check_out(&p("Lib/bolt.lk")).unwrap();
        lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt edited"));
        lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk"], &[], "asm"));
        let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
        assert!(added.references.is_empty());
        assert!(lab.item("Job/asm.lk").current.links.is_empty());
    }
    // A server that keeps no links: the step is off there too.
    lab.server.keep_no_links(true);
    {
        let mut ws = lab.ws();
        lab.write("Job/asm2.lk", &lk(&["../Lib/bolt.lk"], &[], "asm2"));
        let added = ws.add_noting(&p("Job/asm2.lk")).unwrap();
        assert!(added.references.is_empty());
        assert!(lab.item("Job/asm2.lk").current.links.is_empty());
    }
    lab.server.keep_no_links(false);
}

#[test]
fn a_changed_file_two_levels_down_refuses_before_any_add() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    ws.check_out(&p("Lib/bolt.lk")).unwrap();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt changed"));
    lab.write("Job/sub.lk", &lk(&["../Lib/bolt.lk"], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));

    let err = ws.add_noting(&p("Job/asm.lk")).unwrap_err();
    match &err {
        WorkspaceError::LinkedNotReady { changed, .. } => assert_eq!(texts(changed), vec!["Lib/bolt.lk".to_string()]),
        other => panic!("{other}"),
    }
    assert!(lab.server.find(&p("Job/sub.lk")).unwrap().is_none(), "nothing was added");
    assert!(lab.server.find(&p("Job/asm.lk")).unwrap().is_none());
}

#[test]
fn an_open_file_two_levels_down_refuses_before_any_add() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    ws.set_lock_conventions(vec![Arc::new(OpenExcept(Arc::clone(&lab.open), "asm.lk"))]);
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/sub.lk", &lk(&["../Lib/bolt.lk"], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));
    lab.open.store(true, Ordering::SeqCst);

    let err = ws.add_noting(&p("Job/asm.lk")).unwrap_err();
    match &err {
        WorkspaceError::LinkedNotReady { open, .. } => assert!(texts(open).contains(&"Lib/bolt.lk".to_string()), "{err}"),
        other => panic!("{other}"),
    }
    assert!(lab.server.find(&p("Job/sub.lk")).unwrap().is_none(), "nothing was added");
}

#[test]
fn what_a_linked_file_could_not_send_is_said_with_its_name() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Job/sub.lk", &lk(&["../../far.lk"], &[], "sub"));
    lab.write("Job/asm.lk", &lk(&["sub.lk"], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let lines = added.references.lines();
    assert!(
        lines.iter().any(|l| l == "Job/sub.lk links ../../far.lk, which is not in the PDM (outside the PDM folder)."),
        "{lines:?}"
    );
}

#[test]
fn a_check_out_on_another_computer_brings_the_linked_files() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/plate.lk", &lk(&[], &[], "plate"));
    lab.write("Job/asm.lk", &lk(&["plate.lk", "../Lib/bolt.lk"], &[], "asm"));
    ws.add_noting(&p("Job/asm.lk")).unwrap();

    // Another computer, with an empty root, checks out only the assembly.
    let other = tempfile::tempdir().unwrap();
    let mut there = Workspace::open(other.path(), &lab.server, me()).unwrap();
    there.set_design_links(vec![Arc::new(LkLinks)]);
    there.check_out(&p("Job/asm.lk")).unwrap();
    assert_eq!(std::fs::read(p("Job/plate.lk").to_local(other.path())).unwrap(), lk(&[], &[], "plate"));
    assert_eq!(std::fs::read(p("Lib/bolt.lk").to_local(other.path())).unwrap(), lk(&[], &[], "bolt"));
}

#[test]
fn a_part_used_two_times_counts_two_and_a_drawing_adds_nothing() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/asm.lk", &json!({ "links": [{ "path": "../Lib/bolt.lk", "count": 2 }], "sources": [], "body": "asm" }).to_string().into_bytes());
    ws.add_noting(&p("Job/asm.lk")).unwrap();
    let bolt = lab.item("Lib/bolt.lk");
    let want = Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal };
    let sent = lab.server.sent_uses().unwrap();
    assert_eq!(sent.links.len(), 2);
    assert_eq!(collapse_links(&sent.links), vec![(want.clone(), 2)]);

    // Two string links and one drawing source of the bolt: two placements. A part wins the kind, and the drawing adds nothing.
    lab.write("Job/asm2.lk", &lk(&["../Lib/bolt.lk", "../Lib/bolt.lk"], &["../Lib/bolt.lk"], "asm2"));
    ws.add_noting(&p("Job/asm2.lk")).unwrap();
    let sent = lab.server.sent_uses().unwrap();
    assert_eq!(collapse_links(&sent.links), vec![(want.clone(), 2)]);

    // A drawing alone: one use, and the drawing kind.
    lab.write("Job/dwg.lk", &lk(&[], &["../Lib/bolt.lk"], "dwg"));
    ws.add_noting(&p("Job/dwg.lk")).unwrap();
    let sent = lab.server.sent_uses().unwrap();
    assert_eq!(collapse_links(&sent.links), vec![(Link { kind: LinkKind::Drawing, ..want }, 1)]);
}

#[test]
fn a_missing_file_used_two_times_is_one_name_with_two_uses() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Job/asm.lk", &json!({ "links": [{ "path": "none.lk", "count": 2 }], "sources": [], "body": "asm" }).to_string().into_bytes());
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let sent = lab.server.sent_uses().unwrap();
    assert_eq!(collapse_unresolved(&sent.unresolved), vec![(Unresolved { name: "none.lk".into(), kind: LinkKind::Model, bom_type: BomType::Normal }, 2)]);
    let lines = added.references.lines();
    assert_eq!(lines.iter().filter(|l| l.contains("none.lk is not in the PDM")).count(), 1, "{lines:?}");
}

#[cfg(unix)]
#[test]
fn a_symlink_that_points_outside_is_left_out_and_not_added() {
    let lab = Lab::new();
    let outside = tempfile::tempdir().unwrap();
    let far = outside.path().join("far.lk");
    std::fs::write(&far, lk(&[], &[], "far")).unwrap();
    let ext = p("Job/ext.lk").to_local(lab.root.path());
    std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&far, &ext).unwrap();
    lab.write("Job/asm.lk", &lk(&["ext.lk"], &[], "asm"));

    let mut ws = lab.ws();
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    assert!(lab.server.find(&p("Job/ext.lk")).unwrap().is_none());
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.unresolved.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), vec!["ext.lk"]);
    assert!(added.references.lines().iter().any(|l| l == "ext.lk is not in the PDM (outside the PDM folder)."));
    assert_eq!(std::fs::read(&far).unwrap(), lk(&[], &[], "far"));
    assert!(!std::fs::metadata(&far).unwrap().permissions().readonly());
}

#[cfg(unix)]
#[test]
fn a_symlink_inside_the_root_links_the_real_file() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    let alias = p("Job/alias.lk").to_local(lab.root.path());
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(p("Lib/bolt.lk").to_local(lab.root.path()), &alias).unwrap();
    lab.write("Job/asm.lk", &lk(&["alias.lk"], &[], "asm"));

    ws.add_noting(&p("Job/asm.lk")).unwrap();
    let bolt = lab.item("Lib/bolt.lk");
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
    assert!(lab.server.find(&p("Job/alias.lk")).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn a_folder_symlink_that_points_outside_is_outside() {
    let lab = Lab::new();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("far.lk"), lk(&[], &[], "far")).unwrap();
    let ext = p("Job/ext").to_local(lab.root.path());
    std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(outside.path(), &ext).unwrap();
    lab.write("Job/asm.lk", &lk(&["ext/far.lk"], &[], "asm"));

    let mut ws = lab.ws();
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.unresolved.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), vec!["ext/far.lk"]);
    assert!(lab.server.find(&p("Job/ext/far.lk")).unwrap().is_none());
    assert!(added.references.lines().iter().any(|l| l == "ext/far.lk is not in the PDM (outside the PDM folder)."));
}

#[test]
fn over_the_limit_the_links_stay_and_the_names_go() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    let mut links = vec!["../Lib/bolt.lk".to_string()];
    for i in 0..5000 {
        links.push(format!("m{i}.lk"));
    }
    let refs: Vec<&str> = links.iter().map(String::as_str).collect();
    lab.write("Job/asm.lk", &lk(&refs, &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let bolt = lab.item("Lib/bolt.lk");
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
    assert!(asm.current.unresolved.is_empty());
    let lines = added.references.lines();
    assert!(lines.iter().any(|l| l.contains("leaves out the 5000 names")), "{lines:?}");
}

#[test]
fn an_empty_link_name_is_left_out_alone() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    ws.add_noting(&p("Lib/bolt.lk")).unwrap();
    lab.write("Job/asm.lk", &lk(&["../Lib/bolt.lk", ""], &[], "asm"));

    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let bolt = lab.item("Lib/bolt.lk");
    let asm = lab.item("Job/asm.lk");
    assert_eq!(asm.current.links, vec![Link { item: bolt.id.clone(), version: bolt.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }]);
    assert!(asm.current.unresolved.is_empty());
    let lines = added.references.lines();
    assert!(lines.iter().any(|l| l == "A link with an empty name is not sent to the server."), "{lines:?}");
}

#[test]
fn a_bom_type_of_a_link_is_read_and_an_unknown_word_is_noted() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    let asm = json!({
        "links": [{ "path": "../Lib/bolt.lk", "bom_type": "reference" }, { "path": "../Lib/bolt.lk", "bom_type": "weird" }],
        "sources": [],
        "body": "asm",
    });
    lab.write("Job/asm.lk", &asm.to_string().into_bytes());
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let sent = lab.server.sent_uses().unwrap();
    let typed = collapse_links_typed(&sent.links);
    assert_eq!(typed.len(), 1);
    assert_eq!(typed[0].count, 2);
    assert_eq!(typed[0].types, BTreeMap::from([(BomType::Normal, 1), (BomType::Reference, 1)]));
    let lines = added.references.lines();
    assert!(lines.iter().any(|l| l == "Job/asm.lk: the BOM type \"weird\" is new to this agent, so it counts as normal."), "{lines:?}");
    // The memory server keeps no BOM types, so the note is said once, however many uses are typed.
    assert_eq!(lines.iter().filter(|l| l.contains("does not keep BOM types")).count(), 1, "{lines:?}");
}

#[test]
fn the_note_about_a_server_without_bom_types_is_said_once_for_all_levels() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    let typed = |path: &str, body: &str| json!({ "links": [{ "path": path, "bom_type": "phantom" }], "sources": [], "body": body }).to_string().into_bytes();
    lab.write("Lib/bolt.lk", &lk(&[], &[], "bolt"));
    lab.write("Job/set.lk", &typed("../Lib/bolt.lk", "set"));
    lab.write("Job/asm.lk", &typed("set.lk", "asm"));
    let added = ws.add_noting(&p("Job/asm.lk")).unwrap();
    let lines = added.references.lines();
    assert_eq!(lines.iter().filter(|l| l.contains("does not keep BOM types")).count(), 1, "{lines:?}");
}

#[test]
fn an_add_and_a_check_in_say_whether_the_design_has_bodies_of_its_own() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    let design = |own: Option<bool>, body: &str| json!({ "links": [], "sources": [], "own_bodies": own, "body": body }).to_string().into_bytes();
    lab.write("Job/set.lk", &design(Some(true), "one"));
    ws.add_noting(&p("Job/set.lk")).unwrap();
    assert_eq!(lab.server.sent_uses().unwrap().own_bodies, Some(true));
    ws.check_out(&p("Job/set.lk")).unwrap();
    lab.write("Job/set.lk", &design(Some(false), "two"));
    check_in(&mut ws, "Job/set.lk").unwrap();
    assert_eq!(lab.server.sent_uses().unwrap().own_bodies, Some(false));
    ws.check_out(&p("Job/set.lk")).unwrap();
    lab.write("Job/set.lk", &design(None, "three"));
    check_in(&mut ws, "Job/set.lk").unwrap();
    assert_eq!(lab.server.sent_uses().unwrap().own_bodies, None);
}
