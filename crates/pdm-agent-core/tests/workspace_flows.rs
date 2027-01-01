//! Check-out, check-in, undo, add and get, with a fake CAD connector (which can say what is open
//! and unsaved) and the plain-files connector (which can't).
//!
//! The flows that use the server run twice: `memory::*` against the in-memory server, and
//! `live::*` against the PDM server when these are set (otherwise they print "skipped"):
//! - `PDM_LIVE_SERVER`: its address (https, or http on this computer);
//! - `PDM_LIVE_TOKEN_A`, `PDM_LIVE_TOKEN_B`: sign-in tokens of two users (the designer and the
//!   engineer), editors or admins;
//! - `PDM_LIVE_PROJECT`: a project on the server. Each live test works in its own folder there.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::server::BomType;
use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus, OpenDocument, Operation};
use pdm_agent_core::files::FilesConnector;
use pdm_agent_core::fsutil::{is_read_only, set_read_only};
use pdm_agent_core::lock::LockConvention;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, Link, LinkKind, MemoryServer, Server, ServerError};
use pdm_agent_core::workspace::{CheckIn, Generated, LocalState, SavedCheck, Workspace, WorkspaceError, saved_check};
use pdm_agent_http::HttpServer;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// A CAD program whose open documents the test sets.
struct FakeCad {
    info: ConnectorInfo,
    open: Arc<Mutex<Vec<OpenDocument>>>,
}

impl Connector for FakeCad {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::OpenDocuments].into_iter().collect()
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn open_documents(&mut self) -> pdm_agent_core::connector::Result<Vec<OpenDocument>> {
        Ok(self.open.lock().unwrap().clone())
    }
}

fn doc(name: &str, dirty: Option<bool>) -> OpenDocument {
    OpenDocument { name: name.into(), path: None, dirty, read_only: Some(false), active: true }
}

fn registry() -> (Registry, Arc<Mutex<Vec<OpenDocument>>>) {
    let open = Arc::new(Mutex::new(Vec::new()));
    let cad = FakeCad { info: ConnectorInfo { id: "cad".into(), kind: "test".into(), extensions: vec!["sc".into()] }, open: Arc::clone(&open) };
    let config = AgentConfig::from_toml("[[connector]]\nid = \"drawings\"\nkind = \"files\"\nextensions = [\"pdf\"]\nprogram = \"C:/no/viewer.exe\"\n").unwrap();
    let files = FilesConnector::from_config(&config.connectors[0]);
    (Registry::new(vec![Box::new(cad), Box::new(files)]), open)
}

fn designer() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}
fn engineer() -> Holder {
    Holder { user: "engineer".into(), host: "PC2".into() }
}
fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}
fn yes(_: &Path, _: &str) -> bool {
    true
}
fn no(_: &Path, _: &str) -> bool {
    false
}

fn write(ws: &Workspace, path: &ProjectPath, bytes: &[u8]) {
    let f = ws.local_path(path);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    if f.exists() {
        set_read_only(&f, false).unwrap();
    }
    std::fs::write(f, bytes).unwrap();
}

/// Where a flow runs: the two people, the server each talks to, and where its files go.
struct Bed {
    servers: Servers,
    designer: Holder,
    engineer: Holder,
    /// `""` in memory; `<project>/<test>-<run>/` live, so tests don't meet each other's files.
    prefix: String,
}

enum Servers {
    /// One in-memory server both people share.
    Memory(Box<MemoryServer>),
    /// One sign-in each.
    Live { designer: Box<HttpServer>, engineer: Box<HttpServer> },
}

impl Bed {
    fn memory() -> Bed {
        Bed { servers: Servers::Memory(Box::new(MemoryServer::new())), designer: designer(), engineer: engineer(), prefix: String::new() }
    }

    /// The live bed for `test`, or `None` (and a "skipped" line) when it isn't configured.
    fn live(test: &str) -> Option<Bed> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let (Some(url), Some(a), Some(b), Some(project)) =
            (var("PDM_LIVE_SERVER"), var("PDM_LIVE_TOKEN_A"), var("PDM_LIVE_TOKEN_B"), var("PDM_LIVE_PROJECT"))
        else {
            eprintln!("skipped live::{test}: set PDM_LIVE_SERVER, PDM_LIVE_TOKEN_A, PDM_LIVE_TOKEN_B and PDM_LIVE_PROJECT");
            return None;
        };
        let timeout = Duration::from_secs(60);
        let designer_server = HttpServer::connect(&url, &a, timeout).expect("the designer's sign-in");
        let engineer_server = HttpServer::connect(&url, &b, timeout).expect("the engineer's sign-in");
        static RUN: OnceLock<String> = OnceLock::new();
        let run = RUN.get_or_init(|| {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            format!("{:x}", nanos % 0xffff_ffff)
        });
        eprintln!("live::{test}: running against the PDM server");
        Some(Bed {
            designer: designer_server.holder("PC1"),
            engineer: engineer_server.holder("PC2"),
            servers: Servers::Live { designer: Box::new(designer_server), engineer: Box::new(engineer_server) },
            prefix: format!("{project}/{test}-{run}/"),
        })
    }

    /// The server as the designer reaches it.
    fn a(&self) -> &dyn Server {
        match &self.servers {
            Servers::Memory(m) => m.as_ref(),
            Servers::Live { designer, .. } => designer.as_ref(),
        }
    }

    /// The server as the engineer reaches it.
    fn b(&self) -> &dyn Server {
        match &self.servers {
            Servers::Memory(m) => m.as_ref(),
            Servers::Live { engineer, .. } => engineer.as_ref(),
        }
    }

    fn p(&self, s: &str) -> ProjectPath {
        p(&format!("{}{s}", self.prefix))
    }
}

/// Each flow that uses the server runs as `memory::<name>` and as `live::<name>`.
macro_rules! flows {
    ($($name:ident),* $(,)?) => {
        mod memory {
            $( #[test] fn $name() { super::$name(&super::Bed::memory()) } )*
        }
        mod live {
            $( #[test] fn $name() { if let Some(bed) = super::Bed::live(stringify!($name)) { super::$name(&bed) } } )*
        }
    };
}

flows!(
    add_check_out_edit_check_in,
    unsaved_changes_in_the_program_stop_a_check_in,
    a_file_type_only_the_files_connector_knows_asks_the_user,
    leases_keep_two_people_apart_and_a_stale_base_is_refused,
    undo_check_out_keeps_or_discards_changes,
    a_discard_with_no_local_file_keeps_nothing,
    a_discard_is_refused_while_the_file_is_open,
    a_discard_whose_release_fails_names_the_kept_copy,
    changes_without_a_check_out_are_never_overwritten,
    checking_out_an_assembly_fetches_its_parts,
    an_unchanged_check_in_just_gives_the_lease_back,
    a_file_the_agent_has_no_record_of_is_adopted_or_refused_never_overwritten,
    edits_survive_a_lost_record,
    a_file_a_program_has_open_is_not_replaced,
    check_outs_are_renewed_and_a_taken_one_is_reported,
);

fn check_outs_are_renewed_and_a_taken_one_is_reported(bed: &Bed) {
    use pdm_agent_core::workspace::{RENEW_EVERY, Renewal};
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), bed.a(), bed.designer.clone()).unwrap();
    let mut b = Workspace::open(rb.path(), bed.b(), bed.engineer.clone()).unwrap();
    let (kept, lapsed, taken) = (bed.p("Renew/kept.sc"), bed.p("Renew/lapsed.sc"), bed.p("Renew/taken.sc"));
    let mut ids = Vec::new();
    for path in [&kept, &lapsed, &taken] {
        write(&a, path, b"v1");
        ids.push(a.add(path).unwrap().id);
        a.check_out(path).unwrap();
    }
    write(&a, &taken, b"a's edits");

    // `lapsed`: the lease went away (on the real server it would have expired) and nobody took it.
    bed.a().release(&ids[1], &bed.designer).unwrap();
    // `taken`: it went away and the engineer checked it out.
    bed.a().release(&ids[2], &bed.designer).unwrap();
    b.check_out(&taken).unwrap();

    let mut renewals = a.renew_leases();
    renewals.sort_by_key(|r| format!("{r:?}"));
    let expected = {
        let mut e = vec![
            Renewal::Renewed(kept.clone()),
            Renewal::Ended(lapsed.clone()),
            Renewal::Lost { path: taken.clone(), holder: bed.engineer.clone() },
        ];
        e.sort_by_key(|r| format!("{r:?}"));
        e
    };
    assert_eq!(renewals, expected);
    assert!(bed.a().item(&ids[1]).unwrap().lease.is_none(), "a free lease on an unchanged check-out ends it here");
    assert!(is_read_only(&a.local_path(&lapsed)).unwrap(), "the ended check-out's file is read-only");
    assert_eq!(bed.a().item(&ids[2]).unwrap().lease.unwrap().holder, bed.engineer, "a taken lease is left with its new holder");
    assert_eq!(std::fs::read(a.local_path(&taken)).unwrap(), b"a's edits", "local edits are never touched");

    // A long-running agent renews at most every RENEW_EVERY.
    assert_eq!(a.renew_leases_if_due(RENEW_EVERY), None);
    assert!(a.renew_leases_if_due(std::time::Duration::ZERO).is_some());
}

fn add_check_out_edit_check_in(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Project A/Bracket.sc");

    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    assert!(is_read_only(&ws.local_path(&bracket)).unwrap(), "added files are read-only");
    assert!(matches!(ws.add(&bracket), Err(WorkspaceError::AlreadyInPdm(_))));

    let out = ws.check_out(&bracket).unwrap();
    assert_eq!((out.number, out.kept_changes_from), (1, None));
    assert!(!is_read_only(&out.path).unwrap());
    assert_eq!(bed.a().item(&item.id).unwrap().lease.unwrap().holder, bed.designer);

    write(&ws, &bracket, b"v2");
    let CheckIn::NewVersion(v2) = ws.check_in(&bracket, &mut reg, &mut no, false).unwrap() else { panic!("expected a new version") };
    assert_eq!(v2.number, 2);
    assert!(is_read_only(&ws.local_path(&bracket)).unwrap(), "checked-in files are read-only again");
    assert!(bed.a().item(&item.id).unwrap().lease.is_none());
    let st = ws.status().unwrap();
    assert_eq!((st[0].local, st[0].checked_out, st[0].number, st[0].server_number), (LocalState::Unchanged, false, 2, Some(2)));

    // The record survives a restart of the agent.
    drop(ws);
    let ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    assert_eq!(ws.state().get(&bracket).unwrap().number, 2);
}

fn unsaved_changes_in_the_program_stop_a_check_in(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let (mut reg, open) = registry();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    write(&ws, &bracket, b"saved part");

    // The program has "Bracket" open with unsaved changes: refused, nothing uploaded.
    *open.lock().unwrap() = vec![doc("Plate", Some(false)), doc("Bracket", Some(true))];
    match ws.check_in(&bracket, &mut reg, &mut yes, false) {
        Err(WorkspaceError::Unsaved { document, connector, .. }) => assert_eq!((document.as_str(), connector.as_str()), ("Bracket", "cad")),
        other => panic!("{other:?}"),
    }
    assert_eq!(bed.a().find(&bracket).unwrap().unwrap().current.number, 1);

    // Open but not saying: the user is asked.
    *open.lock().unwrap() = vec![doc("Bracket", None)];
    assert!(matches!(ws.check_in(&bracket, &mut reg, &mut no, false), Err(WorkspaceError::NotConfirmedSaved { .. })));

    // Saved: it goes in, without asking.
    *open.lock().unwrap() = vec![doc("Bracket", Some(false))];
    assert!(matches!(ws.check_in(&bracket, &mut reg, &mut no, false), Ok(CheckIn::NewVersion(_))));
}

fn a_file_type_only_the_files_connector_knows_asks_the_user(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let drawing = bed.p("Drawings/Bracket.pdf");
    write(&ws, &drawing, b"pdf1");
    ws.add(&drawing).unwrap();
    ws.check_out(&drawing).unwrap();
    write(&ws, &drawing, b"pdf2");

    assert!(matches!(saved_check(&mut reg, &ws.local_path(&drawing)), SavedCheck::CantTell(_)));
    let mut asked = Vec::new();
    let mut refuse = |f: &Path, why: &str| {
        asked.push((f.to_path_buf(), why.to_string()));
        false
    };
    assert!(matches!(ws.check_in(&drawing, &mut reg, &mut refuse, false), Err(WorkspaceError::NotConfirmedSaved { .. })));
    assert_eq!(asked.len(), 1);
    assert!(asked[0].1.contains("drawings can't list"), "{asked:?}");
    assert!(matches!(ws.check_in(&drawing, &mut reg, &mut yes, false), Ok(CheckIn::NewVersion(v)) if v.number == 2));

    // A type no connector handles is the same: the user confirms.
    let notes = bed.p("notes.txt");
    write(&ws, &notes, b"n");
    ws.add(&notes).unwrap();
    ws.check_out(&notes).unwrap();
    write(&ws, &notes, b"n2");
    assert!(matches!(ws.check_in(&notes, &mut reg, &mut no, false), Err(WorkspaceError::NotConfirmedSaved { why, .. }) if why.contains("no connector")));
}

fn leases_keep_two_people_apart_and_a_stale_base_is_refused(bed: &Bed) {
    let (mut reg, _) = registry();
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), bed.a(), bed.designer.clone()).unwrap();
    let mut b = Workspace::open(rb.path(), bed.b(), bed.engineer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&a, &bracket, b"v1");
    let item = a.add(&bracket).unwrap();

    a.check_out(&bracket).unwrap();
    assert!(matches!(b.check_out(&bracket), Err(WorkspaceError::Server(ServerError::LeasedByOther(l))) if l.holder == bed.designer));
    let st = b.status().unwrap();
    assert!(st.is_empty(), "b has no local copy yet");

    // a's lease is broken (an admin), b checks in version 2 meanwhile, a still has edits on 1.
    write(&a, &bracket, b"a's edits on v1");
    bed.a().release(&item.id, &bed.designer).unwrap();
    b.check_out(&bracket).unwrap();
    write(&b, &bracket, b"b's v2");
    b.check_in(&bracket, &mut reg, &mut yes, false).unwrap();

    // a checks out again: the edits stay, and check-in says the base is stale.
    let out = a.check_out(&bracket).unwrap();
    assert_eq!((out.number, out.kept_changes_from), (2, Some(1)));
    assert_eq!(std::fs::read(a.local_path(&bracket)).unwrap(), b"a's edits on v1");
    match a.check_in(&bracket, &mut reg, &mut yes, false) {
        Err(WorkspaceError::Server(ServerError::StaleBase { current, .. })) => assert_eq!(current.number, 2),
        other => panic!("{other:?}"),
    }
    assert_eq!(bed.a().item(&item.id).unwrap().current.number, 2, "nothing of a's went in");
}

fn undo_check_out_keeps_or_discards_changes(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    write(&ws, &bracket, b"not wanted");

    assert!(matches!(ws.undo_check_out(&bracket, false), Err(WorkspaceError::LocalChanges(_))));
    assert!(bed.a().item(&item.id).unwrap().lease.is_some(), "the lease is kept when nothing was undone");
    let kept = ws.undo_check_out(&bracket, true).unwrap().expect("the changed copy is kept");
    assert!(kept.starts_with(root.path().join(pdm_agent_core::store::STATE_DIR).join(pdm_agent_core::workspace::RECOVERED_DIR)), "{}", kept.display());
    assert!(kept.ends_with(bracket.to_local(Path::new(""))), "{}", kept.display());
    assert_eq!(std::fs::read(&kept).unwrap(), b"not wanted");
    assert_eq!(std::fs::read(ws.local_path(&bracket)).unwrap(), b"v1");
    assert!(is_read_only(&ws.local_path(&bracket)).unwrap());
    assert!(bed.a().item(&item.id).unwrap().lease.is_none());
    assert!(matches!(ws.undo_check_out(&bracket, true), Err(WorkspaceError::NotCheckedOut(_))));
}

fn a_discard_with_no_local_file_keeps_nothing(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    std::fs::remove_file(ws.local_path(&bracket)).unwrap();

    assert_eq!(ws.undo_check_out(&bracket, true).unwrap(), None);
    assert_eq!(std::fs::read(ws.local_path(&bracket)).unwrap(), b"v1");
    assert!(is_read_only(&ws.local_path(&bracket)).unwrap());
    assert!(!root.path().join(pdm_agent_core::store::STATE_DIR).join(pdm_agent_core::workspace::RECOVERED_DIR).exists());
    assert!(bed.a().item(&item.id).unwrap().lease.is_none());
}

fn a_discard_is_refused_while_the_file_is_open(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    ws.set_lock_conventions(vec![Arc::new(Lck)]);
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    write(&ws, &bracket, b"my edits");
    let lock = Lck.lock_for(&ws.local_path(&bracket));
    std::fs::write(&lock, "designer").unwrap();

    assert!(matches!(ws.undo_check_out(&bracket, true), Err(WorkspaceError::OpenInProgram { .. })));
    assert_eq!(std::fs::read(ws.local_path(&bracket)).unwrap(), b"my edits");
    assert!(bed.a().item(&item.id).unwrap().lease.is_some(), "the lease stays");
    assert!(!root.path().join(pdm_agent_core::store::STATE_DIR).join(pdm_agent_core::workspace::RECOVERED_DIR).exists());
    std::fs::remove_file(&lock).unwrap();
}

fn a_discard_whose_release_fails_names_the_kept_copy(bed: &Bed) {
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), bed.a(), bed.designer.clone()).unwrap();
    let mut b = Workspace::open(rb.path(), bed.b(), bed.engineer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&a, &bracket, b"v1");
    let item = a.add(&bracket).unwrap();
    a.check_out(&bracket).unwrap();
    write(&a, &bracket, b"a's edits");

    // a's lease is taken by b, so a's release fails after the changed file was moved aside.
    bed.a().release(&item.id, &bed.designer).unwrap();
    b.check_out(&bracket).unwrap();
    match a.undo_check_out(&bracket, true) {
        Err(WorkspaceError::KeptCopy { kept, cause }) => {
            assert!(matches!(*cause, WorkspaceError::Server(ServerError::LeasedByOther(_))), "{cause:?}");
            assert_eq!(std::fs::read(&kept).unwrap(), b"a's edits");
        }
        other => panic!("{other:?}"),
    }
}

fn changes_without_a_check_out_are_never_overwritten(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    ws.add(&bracket).unwrap();
    // Someone clears the read-only attribute and edits.
    write(&ws, &bracket, b"edited without a check-out");
    assert!(matches!(ws.check_out(&bracket), Err(WorkspaceError::ChangedWithoutCheckOut(_))));
    assert!(matches!(ws.get_latest(&bracket), Err(WorkspaceError::ChangedWithoutCheckOut(_))));
    assert_eq!(std::fs::read(ws.local_path(&bracket)).unwrap(), b"edited without a check-out");
    assert_eq!(ws.status().unwrap()[0].local, LocalState::Changed);
}

fn checking_out_an_assembly_fetches_its_parts(bed: &Bed) {
    let part = bed.b().add(&bed.p("Parts/Pin.sc"), b"pin v1", &bed.engineer, &[]).unwrap();
    let asm = bed
        .b()
        .add(&bed.p("Assemblies/Hinge.sc"), b"hinge", &bed.engineer, &[Link { item: part.id.clone(), version: part.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }])
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();

    ws.check_out(&asm.path).unwrap();
    let pin = ws.local_path(&bed.p("Parts/Pin.sc"));
    if !bed.b().keeps_links() {
        eprintln!("no version links on this server: the parts are not fetched");
        assert!(ws.state().get(&asm.path).unwrap().checked_out, "the assembly is checked out");
        assert!(bed.a().item(&asm.id).unwrap().lease.is_some(), "the server holds the assembly's lease");
        assert!(!pin.exists(), "with no version links there is no part to fetch");
        return;
    }
    assert_eq!(std::fs::read(&pin).unwrap(), b"pin v1");
    assert!(is_read_only(&pin).unwrap(), "linked parts come read-only");
    assert!(!ws.state().get(&bed.p("Parts/Pin.sc")).unwrap().checked_out);
    assert!(bed.a().item(&part.id).unwrap().lease.is_none(), "parts aren't checked out with the assembly");
}

fn an_unchanged_check_in_just_gives_the_lease_back(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    let bracket = bed.p("Bracket.sc");
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    assert_eq!(ws.check_in(&bracket, &mut reg, &mut no, false).unwrap(), CheckIn::Unchanged);
    assert!(bed.a().item(&item.id).unwrap().lease.is_none());
    assert_eq!(bed.a().item(&item.id).unwrap().current.number, 1);
}

fn a_file_the_agent_has_no_record_of_is_adopted_or_refused_never_overwritten(bed: &Bed) {
    let bracket = bed.p("Bracket.sc");
    let item = bed.b().add(&bracket, b"v1", &bed.engineer, &[]).unwrap();

    // Same content as the current version: adopted.
    let r1 = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(r1.path(), bed.a(), bed.designer.clone()).unwrap();
    write(&a, &bracket, b"v1");
    assert_eq!(a.get_latest(&bracket).unwrap().number, 1);
    assert!(a.state().get(&bracket).is_some());

    // Other content: refused, kept, and no lease taken.
    let r2 = tempfile::tempdir().unwrap();
    let mut b = Workspace::open(r2.path(), bed.a(), bed.designer.clone()).unwrap();
    write(&b, &bracket, b"someone's own file");
    assert!(matches!(b.check_out(&bracket), Err(WorkspaceError::Untracked(_))));
    assert!(matches!(b.get_latest(&bracket), Err(WorkspaceError::Untracked(_))));
    assert_eq!(std::fs::read(b.local_path(&bracket)).unwrap(), b"someone's own file");
    assert!(bed.a().item(&item.id).unwrap().lease.is_none());
}

fn edits_survive_a_lost_record(bed: &Bed) {
    let root = tempfile::tempdir().unwrap();
    let bracket = bed.p("Bracket.sc");
    {
        let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
        write(&ws, &bracket, b"v1");
        ws.add(&bracket).unwrap();
        ws.check_out(&bracket).unwrap();
        write(&ws, &bracket, b"a day of edits");
    }
    std::fs::remove_file(pdm_agent_core::store::State::file_path(root.path())).unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    assert!(matches!(ws.check_out(&bracket), Err(WorkspaceError::Untracked(_))));
    assert!(matches!(ws.get_latest(&bracket), Err(WorkspaceError::Untracked(_))));
    assert_eq!(std::fs::read(ws.local_path(&bracket)).unwrap(), b"a day of edits");
}

fn a_file_a_program_has_open_is_not_replaced(bed: &Bed) {
    let (mut reg, _) = registry();
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), bed.a(), bed.designer.clone()).unwrap();
    let mut b = Workspace::open(rb.path(), bed.b(), bed.engineer.clone()).unwrap();
    a.set_lock_conventions(vec![Arc::new(Lck)]);
    let bracket = bed.p("Bracket.sc");
    write(&b, &bracket, b"v1");
    b.add(&bracket).unwrap();
    a.get_latest(&bracket).unwrap();
    b.check_out(&bracket).unwrap();
    write(&b, &bracket, b"v2");
    b.check_in(&bracket, &mut reg, &mut yes, false).unwrap();

    // a's copy is outdated, but a program on a's computer has it open: not replaced.
    let lock = Lck.lock_for(&a.local_path(&bracket));
    std::fs::write(&lock, "designer").unwrap();
    match a.get_latest(&bracket) {
        Err(WorkspaceError::OpenInProgram { by, .. }) => assert!(by.contains("TestCAD"), "{by}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(a.check_out(&bracket), Err(WorkspaceError::OpenInProgram { .. })));
    assert!(bed.a().find(&bracket).unwrap().unwrap().lease.is_none(), "a failed check-out gives the lease back");
    assert_eq!(std::fs::read(a.local_path(&bracket)).unwrap(), b"v1");

    std::fs::remove_file(&lock).unwrap();
    assert_eq!(a.get_latest(&bracket).unwrap().number, 2);
}

/// Live only: an add that stopped after the server made the item, before its first version, is
/// finished by the next add from its owner, and refused for anyone else.
#[test]
fn live_a_half_finished_add_is_finished_by_its_owner() {
    let Some(bed) = Bed::live("a_half_finished_add") else { return };
    let url = std::env::var("PDM_LIVE_SERVER").unwrap();
    let make_item_only = |token: &str, path: &ProjectPath| {
        let r = ureq::post(&format!("{}/items/by-path", url.trim_end_matches('/')))
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .send_string(&serde_json::json!({ "path": path.as_str() }).to_string());
        assert!(r.is_ok(), "making the item: {:?}", r.err());
    };
    let mine = bed.p("Half/mine.sc");
    make_item_only(&std::env::var("PDM_LIVE_TOKEN_A").unwrap(), &mine);
    assert!(bed.a().find(&mine).unwrap().is_none(), "an item with no version is absent to find");
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), bed.a(), bed.designer.clone()).unwrap();
    write(&ws, &mine, b"v1");
    let item = ws.add(&mine).unwrap();
    assert_eq!(item.current.number, 1, "the add was finished");

    let theirs = bed.p("Half/theirs.sc");
    make_item_only(&std::env::var("PDM_LIVE_TOKEN_B").unwrap(), &theirs);
    write(&ws, &theirs, b"mine too");
    assert!(
        matches!(ws.add(&theirs), Err(WorkspaceError::Server(ServerError::Exists(_)))),
        "someone else's half-finished item isn't taken over"
    );
}

#[test]
fn any_spelling_of_a_local_file_resolves() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let ws = Workspace::open(root.path(), &server, designer()).unwrap();
    let want = p("Project A/Bracket.sc");
    let native = ws.local_path(&want);
    assert_eq!(ws.resolve(&native).unwrap(), want);
    assert_eq!(ws.resolve(Path::new("Project A/Bracket.sc")).unwrap(), want);
    if cfg!(windows) {
        let forward = native.to_string_lossy().replace('\\', "/").to_uppercase();
        assert_eq!(ws.resolve(Path::new(&forward)).unwrap().key(), want.key());
    }
    assert!(matches!(ws.resolve(Path::new(if cfg!(windows) { "C:/elsewhere/x.sc" } else { "/elsewhere/x.sc" })), Err(WorkspaceError::NotUnderRoot(_))));
}

/// A test lock convention: `<name>.lck` beside the file means a program has it open now.
struct Lck;

impl pdm_agent_core::lock::LockConvention for Lck {
    fn lock_for(&self, d: &Path) -> std::path::PathBuf {
        d.with_file_name(format!("{}.lck", d.file_name().unwrap().to_string_lossy()))
    }
    fn document_for(&self, l: &Path) -> Option<std::path::PathBuf> {
        Some(l.with_file_name(l.file_name()?.to_str()?.strip_suffix(".lck")?))
    }
    fn read(&self, l: &Path) -> pdm_agent_core::lock::LockState {
        match std::fs::read_to_string(l) {
            Err(_) => pdm_agent_core::lock::LockState::Absent,
            Ok(user) => {
                let now = pdm_agent_core::lock::now_secs();
                pdm_agent_core::lock::LockState::Held(pdm_agent_core::lock::LockInfo {
                    user: user.trim().into(),
                    host: "PC1".into(),
                    app: "TestCAD".into(),
                    opened: now,
                    refreshed: now,
                    stale_after: 180,
                    pid: None,
                })
            }
        }
    }
}

/// A CAD connector whose program keeps lock files, and whose open list can miss a document.
struct LockingCad {
    info: ConnectorInfo,
}

impl Connector for LockingCad {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::OpenDocuments].into_iter().collect()
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn lock_convention(&self) -> Option<Arc<dyn pdm_agent_core::lock::LockConvention>> {
        Some(Arc::new(Lck))
    }
    fn open_documents(&mut self) -> pdm_agent_core::connector::Result<Vec<OpenDocument>> {
        // Only another window's tab, under another name.
        Ok(vec![doc("Plate", Some(false))])
    }
}

#[test]
fn a_lock_with_no_matching_tab_means_ask_the_user() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("Bracket.sc");
    std::fs::write(&file, b"x").unwrap();
    let cad = LockingCad { info: ConnectorInfo { id: "cad".into(), kind: "test".into(), extensions: vec!["sc".into()] } };
    let mut reg = Registry::new(vec![Box::new(cad)]);

    assert_eq!(saved_check(&mut reg, &file), SavedCheck::Saved, "no lock, no matching tab: not open");
    std::fs::write(Lck.lock_for(&file), "designer").unwrap();
    assert!(matches!(saved_check(&mut reg, &file), SavedCheck::CantTell(why) if why.contains("lock file")));
}

#[test]
fn one_process_per_local_root() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let first = Workspace::open(root.path(), &server, designer()).unwrap();
    assert!(matches!(Workspace::open(root.path(), &server, engineer()), Err(WorkspaceError::Busy(_))));
    drop(first);
    assert!(Workspace::open(root.path(), &server, engineer()).is_ok(), "free again once the first is closed");
}

/// A local root with records belongs to the account that made them: signed in as someone else,
/// the agent won't use it (their check-outs aren't the new account's). An empty one changes hands.
#[test]
fn a_local_root_with_records_keeps_its_account() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let bracket = p("Project A/Bracket.sc");
    {
        let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
        write(&ws, &bracket, b"v1");
        ws.add(&bracket).unwrap();
    }
    let other = Holder { user: "engineer".into(), host: "PC1".into() };
    match Workspace::open(root.path(), &server, other) {
        Err(e @ WorkspaceError::OtherAccount { .. }) => {
            assert!(e.to_string().contains("belong to designer") && e.to_string().contains("signed in as engineer"), "{e}");
        }
        Err(e) => panic!("expected OtherAccount, got {e}"),
        Ok(_) => panic!("expected OtherAccount, got a workspace"),
    }
    assert!(Workspace::open(root.path(), &server, designer()).is_ok(), "the same account still opens it");
    let empty = tempfile::tempdir().unwrap();
    drop(Workspace::open(empty.path(), &server, designer()).unwrap());
    assert!(Workspace::open(empty.path(), &server, engineer()).is_ok(), "an empty root changes hands");
}

/// A memory server with a part `Parts/Pin.sc` (added by the engineer), a new local root, and a
/// link to the pin's current version.
fn pin_and_root() -> (Bed, tempfile::TempDir, Vec<Link>) {
    let bed = Bed::memory();
    let pin = bed.b().add(&bed.p("Parts/Pin.sc"), b"pin", &engineer(), &[]).unwrap();
    let links = vec![Link { item: pin.id, version: pin.current.id, kind: LinkKind::Model, bom_type: BomType::Normal }];
    (bed, tempfile::tempdir().unwrap(), links)
}

#[test]
fn a_generated_file_is_added_with_its_links() {
    let (bed, root, links) = pin_and_root();
    let mut ws = Workspace::open(root.path(), bed.a(), designer()).unwrap();
    let part = bed.p("Parts/Out/Part.dxf");
    let Generated::Added(item) = ws.put_generated(&part, b"part", &links).unwrap() else { panic!("expected Added") };
    assert_eq!(bed.a().item(&item.id).unwrap().current.links, links);
    assert_eq!(std::fs::read(ws.local_path(&part)).unwrap(), b"part");
    assert!(is_read_only(&ws.local_path(&part)).unwrap(), "a generated file is kept read-only");
}

#[test]
fn the_same_bytes_send_nothing() {
    let (bed, root, links) = pin_and_root();
    let mut ws = Workspace::open(root.path(), bed.a(), designer()).unwrap();
    let part = bed.p("Parts/Out/Part.dxf");
    ws.put_generated(&part, b"part", &links).unwrap();
    let Generated::Unchanged(v) = ws.put_generated(&part, b"part", &links).unwrap() else { panic!("expected Unchanged") };
    assert_eq!(v.number, 1);
    assert_eq!(bed.a().find(&part).unwrap().unwrap().current.number, 1, "no new version was sent");
}

#[test]
fn other_bytes_make_a_new_version_with_the_links() {
    let (bed, root, links) = pin_and_root();
    let mut ws = Workspace::open(root.path(), bed.a(), designer()).unwrap();
    let part = bed.p("Parts/Out/Part.dxf");
    ws.put_generated(&part, b"part", &links).unwrap();
    let Generated::NewVersion(v2) = ws.put_generated(&part, b"part two", &links).unwrap() else { panic!("expected NewVersion") };
    assert_eq!(v2.number, 2);
    let item = bed.a().find(&part).unwrap().unwrap();
    assert_eq!(item.current.number, 2);
    assert_eq!(item.current.links, links, "the new version has the links");
    assert!(item.lease.is_none(), "no lease is kept");
    assert_eq!(std::fs::read(ws.local_path(&part)).unwrap(), b"part two");
    assert!(is_read_only(&ws.local_path(&part)).unwrap());
}

#[test]
fn a_local_file_with_no_record_is_refused() {
    let (bed, root, links) = pin_and_root();
    let mut ws = Workspace::open(root.path(), bed.a(), designer()).unwrap();
    let part = bed.p("Parts/Out/Part.dxf");
    write(&ws, &part, b"stray");
    assert!(matches!(ws.put_generated(&part, b"part", &links), Err(WorkspaceError::Untracked(_))));
    assert!(bed.a().find(&part).unwrap().is_none(), "nothing was added");
}

#[test]
fn a_checked_out_part_is_refused() {
    let (bed, root, links) = pin_and_root();
    let mut ws = Workspace::open(root.path(), bed.a(), designer()).unwrap();
    let part = bed.p("Parts/Out/Part.dxf");
    ws.put_generated(&part, b"part", &links).unwrap();
    ws.check_out(&part).unwrap();
    assert!(matches!(ws.put_generated(&part, b"other", &links), Err(WorkspaceError::CheckedOut(_))));
}

/// A get whose local write fails names the design in its error. The name is too long for the
/// temp file of the write, so the write fails for root too.
#[test]
fn a_get_that_cannot_write_names_the_design() {
    let server = MemoryServer::new();
    let root_a = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root_a.path(), &server, designer()).unwrap();
    let name = format!("{}.sc", "a".repeat(247));
    let path = p(&name);
    write(&a, &path, b"design");
    a.add(&path).unwrap();

    let root_b = tempfile::tempdir().unwrap();
    let mut b = Workspace::open(root_b.path(), &server, engineer()).unwrap();
    let err = b.get_latest(&path).unwrap_err().to_string();
    assert!(err.contains(&name), "{err}");
    assert!(err.contains("could not write"), "{err}");
}

/// Which server call moves the local file away, so that the local mark after it fails.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    Add,
    CheckOut,
    CheckIn,
    Release,
}

/// The memory server, with one local file that is moved away once, after the chosen call. The mark
/// that follows the call then fails with `NotFound`. The file is then at [`moved`]. Each other call goes to the memory server.
struct Vanish {
    inner: MemoryServer,
    armed: Mutex<Option<(std::path::PathBuf, Step)>>,
}

/// Where [`Vanish`] puts the file.
fn moved(file: &std::path::Path) -> std::path::PathBuf {
    file.with_extension("moved")
}

type ServerResult<T> = pdm_agent_core::server::Result<T>;

impl Vanish {
    fn arm(&self, file: std::path::PathBuf, step: Step) {
        *self.armed.lock().unwrap() = Some((file, step));
    }

    /// Move the armed file away when the call is the armed one, then disarm.
    fn vanish(&self, step: Step) {
        let mut armed = self.armed.lock().unwrap();
        if armed.as_ref().is_some_and(|(_, at)| *at == step)
            && let Some((file, _)) = armed.take()
        {
            std::fs::rename(&file, moved(&file)).unwrap();
        }
    }
}

impl Server for Vanish {
    fn item(&self, id: &str) -> ServerResult<pdm_agent_core::server::Item> {
        self.inner.item(id)
    }
    fn find(&self, path: &ProjectPath) -> ServerResult<Option<pdm_agent_core::server::Item>> {
        self.inner.find(path)
    }
    fn path_check(&self, path: &ProjectPath) -> ServerResult<pdm_agent_core::server::PathCheck> {
        self.inner.path_check(path)
    }
    fn version_of(&self, item: &str, id: &str) -> ServerResult<pdm_agent_core::server::Version> {
        self.inner.version_of(item, id)
    }
    fn download(&self, version: &str) -> ServerResult<Vec<u8>> {
        self.inner.download(version)
    }
    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> ServerResult<pdm_agent_core::server::Item> {
        self.inner.add(path, bytes, by, links)
    }
    fn add_numbered(
        &self,
        path: &ProjectPath,
        by: &Holder,
        uses: &pdm_agent_core::server::Uses,
        fields: &pdm_agent_core::server::ItemFields,
        first: &mut dyn FnMut(&str) -> std::result::Result<Vec<u8>, String>,
    ) -> ServerResult<pdm_agent_core::server::Item> {
        let item = self.inner.add_numbered(path, by, uses, fields, first)?;
        self.vanish(Step::Add);
        Ok(item)
    }
    fn check_out(&self, item: &str, holder: &Holder) -> ServerResult<pdm_agent_core::server::Lease> {
        let lease = self.inner.check_out(item, holder)?;
        self.vanish(Step::CheckOut);
        Ok(lease)
    }
    fn release(&self, item: &str, holder: &Holder) -> ServerResult<()> {
        self.inner.release(item, holder)?;
        self.vanish(Step::Release);
        Ok(())
    }
    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool) -> ServerResult<pdm_agent_core::server::Version> {
        self.inner.check_in(item, base, bytes, holder, links, keep_lease)
    }
    fn check_in_noted(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool, note: &str) -> ServerResult<pdm_agent_core::server::Version> {
        self.inner.check_in_noted(item, base, bytes, holder, links, keep_lease, note)
    }
    #[allow(clippy::too_many_arguments)]
    fn check_in_using(
        &self,
        item: &str,
        base: &str,
        bytes: &[u8],
        holder: &Holder,
        uses: &pdm_agent_core::server::Uses,
        keep_lease: bool,
        note: Option<&str>,
    ) -> ServerResult<pdm_agent_core::server::Version> {
        let version = self.inner.check_in_using(item, base, bytes, holder, uses, keep_lease, note)?;
        self.vanish(Step::CheckIn);
        Ok(version)
    }
    fn items(&self) -> ServerResult<Vec<pdm_agent_core::server::Item>> {
        self.inner.items()
    }
    fn versions(&self, item: &str) -> ServerResult<Vec<pdm_agent_core::server::Version>> {
        self.inner.versions(item)
    }
    fn keeps_links(&self) -> bool {
        self.inner.keeps_links()
    }
    fn keeps_unresolved(&self) -> bool {
        self.inner.keeps_unresolved()
    }
    fn role(&self) -> Option<String> {
        self.inner.role()
    }
    fn offers(&self, feature: &str) -> bool {
        self.inner.offers(feature)
    }
    fn properties(&self, item: &str) -> ServerResult<std::collections::BTreeMap<String, serde_json::Value>> {
        self.inner.properties(item)
    }
    fn set_property(&self, item: &str, key: &str, value: &serde_json::Value) -> ServerResult<()> {
        self.inner.set_property(item, key, value)
    }
    fn item_fields(&self, item: &str) -> ServerResult<pdm_agent_core::server::ItemFields> {
        self.inner.item_fields(item)
    }
    fn set_description(&self, item: &str, text: &str) -> ServerResult<()> {
        self.inner.set_description(item, text)
    }
    fn part_number_taken(&self, number: &str) -> ServerResult<bool> {
        self.inner.part_number_taken(number)
    }
}

/// A check-out whose read-only mark fails gives its lease back, so the server holds no lease.
#[test]
fn a_failed_check_out_mark_gives_the_lease_back() {
    let server = Vanish { inner: MemoryServer::new(), armed: Mutex::new(None) };
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
    let bracket = p("Project A/Bracket.sc");
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();

    server.arm(ws.local_path(&bracket), Step::CheckOut);
    let err = match ws.check_out(&bracket) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("the failed mark is an error"),
    };
    assert!(err.contains("could not clear the read-only mark of"), "{err}");
    assert!(server.item(&item.id).unwrap().lease.is_none(), "the lease is given back");
}

/// A second check-out of a file that is checked out here, whose mark fails: the lease stays, because
/// the file can hold changes that are not checked in. The record and the changes stay too.
#[test]
fn a_failed_mark_keeps_a_check_out_that_was_there() {
    let server = Vanish { inner: MemoryServer::new(), armed: Mutex::new(None) };
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let bracket = p("Project A/Bracket.sc");
    let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
    write(&ws, &bracket, b"v1");
    let item = ws.add(&bracket).unwrap();
    ws.check_out(&bracket).unwrap();
    write(&ws, &bracket, b"my changes");
    let local = ws.local_path(&bracket);

    server.arm(local.clone(), Step::CheckOut);
    let err = ws.check_out(&bracket).unwrap_err().to_string();
    assert!(err.contains("could not clear the read-only mark of"), "{err}");
    std::fs::rename(moved(&local), &local).unwrap();

    let lease = server.item(&item.id).unwrap().lease.expect("the lease stays");
    assert_eq!(lease.holder, designer());
    let record = ws.state().get(&bracket).unwrap();
    assert!(record.checked_out, "the check-out stays in the record");
    assert_eq!(record.number, 1);
    assert_eq!(std::fs::read(&local).unwrap(), b"my changes");
    ws.check_in(&bracket, &mut reg, &mut |_, _| true, false).unwrap();
    assert_eq!(server.item(&item.id).unwrap().current.number, 2);
}

/// A check-out that must download the file, and can't write it. A new check-out gives its lease back.
/// A file that was checked out here before, and is missing now, keeps its lease. The name is too long
/// for the temp file of the write.
#[test]
fn a_failed_download_gives_back_only_a_new_check_out() {
    let server = MemoryServer::new();
    let root_a = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root_a.path(), &server, designer()).unwrap();
    let path = p(&format!("{}.sc", "a".repeat(247)));
    write(&a, &path, b"design");
    let item = a.add(&path).unwrap();

    let root_b = tempfile::tempdir().unwrap();
    let mut b = Workspace::open(root_b.path(), &server, engineer()).unwrap();
    let err = b.check_out(&path).unwrap_err().to_string();
    assert!(err.contains("could not write"), "{err}");
    assert!(server.item(&item.id).unwrap().lease.is_none(), "the new lease is given back");

    a.check_out(&path).unwrap();
    std::fs::remove_file(a.local_path(&path)).unwrap();
    let err = a.check_out(&path).unwrap_err().to_string();
    assert!(err.contains("could not write"), "{err}");
    assert_eq!(server.item(&item.id).unwrap().lease.expect("the lease stays").holder, designer());
    assert!(a.state().get(&path).unwrap().checked_out, "the check-out stays in the record");
}

/// A check-in whose read-only mark fails still saves the record: the version is in the PDM, the
/// error says so, and a new workspace on the same root has version 2 and no check-out.
#[test]
fn a_failed_check_in_mark_saves_the_new_version() {
    let server = Vanish { inner: MemoryServer::new(), armed: Mutex::new(None) };
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let bracket = p("Project A/Bracket.sc");
    let item_id = {
        let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
        write(&ws, &bracket, b"v1");
        let item = ws.add(&bracket).unwrap();
        ws.check_out(&bracket).unwrap();
        write(&ws, &bracket, b"v2");

        server.arm(ws.local_path(&bracket), Step::CheckIn);
        let err = match ws.check_in(&bracket, &mut reg, &mut no, false) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("the failed mark is an error"),
        };
        assert!(err.contains("is checked in as version 2"), "{err}");
        assert!(err.contains("could not set the read-only mark of"), "{err}");
        item.id
    };
    assert_eq!(server.item(&item_id).unwrap().current.number, 2);
    let ws = Workspace::open(root.path(), &server, designer()).unwrap();
    let record = ws.state().get(&bracket).unwrap();
    assert_eq!(record.number, 2);
    assert!(!record.checked_out, "no check-out is left in the record");
}

/// An add, and a check-in with no change, whose read-only mark fails: each saves its record first,
/// and the error says what is done.
#[test]
fn a_failed_mark_after_an_add_or_an_unchanged_check_in_saves_the_record() {
    let server = Vanish { inner: MemoryServer::new(), armed: Mutex::new(None) };
    let root = tempfile::tempdir().unwrap();
    let (mut reg, _) = registry();
    let bracket = p("Project A/Bracket.sc");
    {
        let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
        write(&ws, &bracket, b"v1");
        server.arm(ws.local_path(&bracket), Step::Add);
        let err = ws.add(&bracket).unwrap_err().to_string();
        assert!(err.contains("is in the PDM as version 1, but"), "{err}");
    }
    let mut ws = Workspace::open(root.path(), &server, designer()).unwrap();
    assert_eq!(ws.state().get(&bracket).unwrap().number, 1);
    ws.check_out(&bracket).unwrap();

    server.arm(ws.local_path(&bracket), Step::Release);
    let err = ws.check_in(&bracket, &mut reg, &mut no, false).unwrap_err().to_string();
    assert!(err.contains("the check-out of Project A/Bracket.sc is given back, but"), "{err}");
    drop(ws);
    let ws = Workspace::open(root.path(), &server, designer()).unwrap();
    assert!(!ws.state().get(&bracket).unwrap().checked_out, "no check-out is left in the record");
}
