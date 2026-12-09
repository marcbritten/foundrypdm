//! The design stamp through the workspace flows, with a fake design type (`.dsg`) whose stamp is a
//! first line `STAMP <id>`: stamped at add (before the upload, so version 1 carries it), recorded
//! at check-out, compared at check-in; another design copied over a checked-out file is refused,
//! one without the stamp too, one that doesn't read too; `--other-design` takes it on purpose;
//! items added before stamps are checked against their base version.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::stamp::{DesignStamp, StampRead};
use pdm_agent_core::store::DesignRecord;
use pdm_agent_core::workspace::{CheckIn, Workspace, WorkspaceError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const KEY: &str = "com.example.pdm-test";

/// `.dsg` files: `STAMP <id>\n` then the design; a file starting `BAD` doesn't read.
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
        if text.starts_with("BAD") {
            return StampRead::Unreadable("garbled".into());
        }
        match text.strip_prefix("STAMP ").and_then(|r| r.split('\n').next()) {
            Some(id) => StampRead::Stamped(id.to_string()),
            None => StampRead::NotStamped,
        }
    }
    fn write(&self, file: &Path, key: &str, id: &str) -> Result<(), String> {
        assert_eq!(key, KEY);
        self.writes.fetch_add(1, Ordering::SeqCst);
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        let body = match text.strip_prefix("STAMP ") {
            Some(r) => r.split_once('\n').map(|x| x.1).unwrap_or_default().to_string(),
            None => text,
        };
        std::fs::write(file, format!("STAMP {id}\n{body}")).map_err(|e| e.to_string())
    }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

fn stamped(ws: &mut Workspace, writes: &Arc<AtomicUsize>) {
    ws.set_design_stamp(Some(KEY.into()), vec![Arc::new(Fake { writes: Arc::clone(writes) })]);
}

fn write(root: &Path, path: &str, text: &str) -> PathBuf {
    let f = p(path).to_local(root);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    if f.exists() {
        pdm_agent_core::fsutil::set_read_only(&f, false).unwrap();
    }
    std::fs::write(&f, text).unwrap();
    f
}

fn check_in(ws: &mut Workspace, path: &str) -> Result<CheckIn, WorkspaceError> {
    let mut reg = Registry::new(Vec::new());
    ws.check_in(&p(path), &mut reg, &mut |_, _| true, false)
}

fn stamp_of(text: &str) -> Option<String> {
    text.strip_prefix("STAMP ").and_then(|r| r.split('\n').next()).map(str::to_string)
}

#[test]
fn designs_are_stamped_at_add_and_another_design_is_refused_at_check_in() {
    let (root, server, writes) = (tempfile::tempdir().unwrap(), MemoryServer::new(), Arc::new(AtomicUsize::new(0)));
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    stamped(&mut ws, &writes);
    // A Save As copy carries the original's stamp: a new item gets a new one anyway.
    write(root.path(), "A/Bracket.dsg", "STAMP copied-from-elsewhere\nbracket v1");
    write(root.path(), "A/Plate.dsg", "plate v1");
    write(root.path(), "A/Notes.pdf", "not a design");
    let bracket = ws.add(&p("A/Bracket.dsg")).unwrap();
    let plate = ws.add(&p("A/Plate.dsg")).unwrap();
    ws.add(&p("A/Notes.pdf")).unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 2, "the PDF isn't a design type");
    let v1 = String::from_utf8(server.download(&bracket.current.id).unwrap()).unwrap();
    let bracket_id = stamp_of(&v1).expect("version 1 carries the stamp");
    assert_ne!(bracket_id, "copied-from-elsewhere");
    let plate_id = stamp_of(&String::from_utf8(server.download(&plate.current.id).unwrap()).unwrap()).unwrap();
    assert_ne!(bracket_id, plate_id);
    assert_eq!(ws.state().get(&p("A/Bracket.dsg")).unwrap().design, DesignRecord::Stamped(bracket_id.clone()));

    // An edit of the same design goes in.
    ws.check_out(&p("A/Bracket.dsg")).unwrap();
    write(root.path(), "A/Bracket.dsg", &format!("STAMP {bracket_id}\nbracket v2"));
    assert!(matches!(check_in(&mut ws, "A/Bracket.dsg").unwrap(), CheckIn::NewVersion(v) if v.number == 2));

    // Plate's design copied over the checked-out Bracket: refused, by name.
    ws.check_out(&p("A/Bracket.dsg")).unwrap();
    write(root.path(), "A/Bracket.dsg", &format!("STAMP {plate_id}\nplate v1"));
    let e = check_in(&mut ws, "A/Bracket.dsg").unwrap_err();
    assert!(matches!(&e, WorkspaceError::OtherDesign { why, .. } if why.contains("stamped as the design of A/Plate.dsg")), "{e}");
    assert!(e.to_string().contains("--other-design"), "{e}");
    // A design with no stamp: refused too; one that doesn't read: refused, never taken as unstamped.
    write(root.path(), "A/Bracket.dsg", "a design from outside the PDM");
    assert!(matches!(check_in(&mut ws, "A/Bracket.dsg").unwrap_err(), WorkspaceError::OtherDesign { why, .. } if why.contains("no PDM stamp")));
    write(root.path(), "A/Bracket.dsg", "BAD bytes");
    assert!(matches!(check_in(&mut ws, "A/Bracket.dsg").unwrap_err(), WorkspaceError::Stamp { .. }));
    assert_eq!(server.find(&p("A/Bracket.dsg")).unwrap().unwrap().current.number, 2, "nothing was checked in");

    // On purpose (`--other-design`): the file takes Bracket's design id and goes in.
    write(root.path(), "A/Bracket.dsg", "a redrawn bracket, new file");
    ws.restamp_as_this_design(&p("A/Bracket.dsg")).unwrap();
    assert!(matches!(check_in(&mut ws, "A/Bracket.dsg").unwrap(), CheckIn::NewVersion(v) if v.number == 3));
    let v3 = String::from_utf8(server.download(&server.find(&p("A/Bracket.dsg")).unwrap().unwrap().current.id).unwrap()).unwrap();
    assert_eq!(stamp_of(&v3).as_deref(), Some(bracket_id.as_str()));
}

#[test]
fn items_from_before_stamps_are_checked_against_their_base_version() {
    let (root, server, writes) = (tempfile::tempdir().unwrap(), MemoryServer::new(), Arc::new(AtomicUsize::new(0)));
    let other = tempfile::tempdir().unwrap();
    // Added before stamps: no key on that computer.
    {
        let mut ws = Workspace::open(other.path(), &server, me()).unwrap();
        write(other.path(), "Old.dsg", "an old design");
        ws.add(&p("Old.dsg")).unwrap();
    }
    // Added with stamps, from another folder.
    {
        let mut ws = Workspace::open(other.path(), &server, me()).unwrap();
        stamped(&mut ws, &writes);
        write(other.path(), "New.dsg", "a new design");
        ws.add(&p("New.dsg")).unwrap();
    }
    let new_id = stamp_of(&String::from_utf8(server.download(&server.find(&p("New.dsg")).unwrap().unwrap().current.id).unwrap()).unwrap()).unwrap();

    // This computer checks both out with no key (records "never read"), then gets the key.
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.check_out(&p("Old.dsg")).unwrap();
    ws.check_out(&p("New.dsg")).unwrap();
    assert_eq!(ws.state().get(&p("New.dsg")).unwrap().design, DesignRecord::Unknown);
    stamped(&mut ws, &writes);

    // New's base is read from the server: stamped, so another file is refused and its own goes in.
    write(root.path(), "New.dsg", "something else entirely");
    assert!(matches!(check_in(&mut ws, "New.dsg").unwrap_err(), WorkspaceError::OtherDesign { .. }));
    write(root.path(), "New.dsg", &format!("STAMP {new_id}\nthe new design, edited"));
    assert!(matches!(check_in(&mut ws, "New.dsg").unwrap(), CheckIn::NewVersion(_)));

    // Old's base has no stamp: an unstamped edit goes in (nothing to compare), but a stamped
    // design (another PDM item's) is refused.
    write(root.path(), "Old.dsg", &format!("STAMP {new_id}\nNew's design"));
    assert!(matches!(check_in(&mut ws, "Old.dsg").unwrap_err(), WorkspaceError::OtherDesign { .. }));
    write(root.path(), "Old.dsg", "the old design, edited");
    assert!(matches!(check_in(&mut ws, "Old.dsg").unwrap(), CheckIn::NewVersion(_)));
}

/// Says every `.dsg` is open in a program.
struct AllOpen;
impl LockConvention for AllOpen {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, _: &Path) -> LockState {
        LockState::Held(LockInfo { user: "u".into(), host: "h".into(), app: "Designer".into(), opened: now_secs(), refreshed: now_secs(), stale_after: 180, pid: None })
    }
}

#[test]
fn a_design_open_in_its_program_isnt_stamped_and_no_key_stamps_nothing() {
    let (root, server, writes) = (tempfile::tempdir().unwrap(), MemoryServer::new(), Arc::new(AtomicUsize::new(0)));
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    stamped(&mut ws, &writes);
    ws.set_lock_conventions(vec![Arc::new(AllOpen)]);
    write(root.path(), "Open.dsg", "open in the program");
    assert!(matches!(ws.add(&p("Open.dsg")).unwrap_err(), WorkspaceError::OpenInProgram { .. }));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(server.find(&p("Open.dsg")).unwrap().is_none(), "nothing was added");

    ws.set_lock_conventions(Vec::new());
    ws.set_design_stamp(None, vec![Arc::new(Fake { writes: Arc::clone(&writes) })]);
    assert!(!ws.stamps(&p("Open.dsg")));
    ws.add(&p("Open.dsg")).unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 0, "no key, no stamp");
}
