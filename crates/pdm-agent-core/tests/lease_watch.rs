//! The lease watch's core, on the in-memory server: a check-out seen from another computer, the
//! take-over, the renewal rule for a lease the server has dropped, and the audit cursor.
//!
//! Two computers of one account are two workspaces with the same user and other host names.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use pdm_agent_core::fsutil::{is_read_only, set_read_only};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server, ServerError};
use pdm_agent_core::workspace::{LeaseSeen, Renewal, Workspace, WorkspaceError};

fn designer() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}
fn designer_pc2() -> Holder {
    Holder { user: "designer".into(), host: "PC2".into() }
}
fn engineer() -> Holder {
    Holder { user: "engineer".into(), host: "PC3".into() }
}
fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn write(ws: &Workspace, path: &ProjectPath, bytes: &[u8]) {
    let f = ws.local_path(path);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    if f.exists() {
        set_read_only(&f, false).unwrap();
    }
    std::fs::write(f, bytes).unwrap();
}

#[test]
fn a_portal_check_out_of_the_same_account_is_seen_as_elsewhere() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/A.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();

    // The portal sends the browser's computer name as the workstation.
    let portal = Holder { user: "designer".into(), host: "BROWSER".into() };
    s.lease_as(&item.id, &portal);
    assert_eq!(a.lease_seen(&path).unwrap(), LeaseSeen::SameAccountElsewhere(portal));

    s.lease_as(&item.id, &designer());
    assert_eq!(a.lease_seen(&path).unwrap(), LeaseSeen::Here, "the same account on this computer is here");

    s.drop_lease(&item.id);
    assert_eq!(a.lease_seen(&path).unwrap(), LeaseSeen::Free);
}

#[test]
fn another_accounts_lease_is_seen_as_another_account() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/B.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();

    s.lease_as(&item.id, &engineer());
    assert_eq!(a.lease_seen(&path).unwrap(), LeaseSeen::OtherAccount(engineer()));
}

#[test]
fn take_over_moves_the_same_accounts_lease_here() {
    let s = MemoryServer::new();
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), &s, designer()).unwrap();
    let mut b = Workspace::open(rb.path(), &s, designer_pc2()).unwrap();
    let path = p("Lease/C.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();
    a.check_out(&path).unwrap();

    assert_eq!(b.lease_seen(&path).unwrap(), LeaseSeen::SameAccountElsewhere(designer()));
    let out = b.take_over(&path).unwrap();
    assert!(!is_read_only(&out.path).unwrap(), "the file is writable here");
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, designer_pc2());
    assert_eq!(b.lease_seen(&path).unwrap(), LeaseSeen::Here);

    // The first computer now sees its check-out taken by the other computer.
    let renewals = a.renew_leases();
    assert_eq!(renewals, vec![Renewal::Lost { path: path.clone(), holder: designer_pc2() }]);
}

#[test]
fn take_over_refuses_another_accounts_lease() {
    let s = MemoryServer::new();
    let (ra, rb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Workspace::open(ra.path(), &s, designer()).unwrap();
    let mut b = Workspace::open(rb.path(), &s, designer_pc2()).unwrap();
    let path = p("Lease/D.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();
    s.lease_as(&item.id, &engineer());

    let err = b.take_over(&path).unwrap_err();
    assert!(matches!(err, WorkspaceError::LeaseRefused { .. }), "{err:?}");
    assert!(err.to_string().contains("engineer"), "the message names the holder: {err}");
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, engineer(), "nothing changed on the server");
}

#[test]
fn a_free_lease_on_an_unchanged_check_out_ends_it_here() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/E.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();
    a.check_out(&path).unwrap();

    // The portal undid the check-out, and someone else then checked in version 2.
    s.drop_lease(&item.id);
    s.check_out(&item.id, &engineer()).unwrap();
    s.check_in(&item.id, &item.current.id, b"v2", &engineer(), &[], false).unwrap();

    assert_eq!(a.renew_leases(), vec![Renewal::Ended(path.clone())]);
    let status = a.status().unwrap().into_iter().find(|st| st.path == path).unwrap();
    assert!(!status.checked_out, "the record is no longer checked out");
    assert!(is_read_only(&a.local_path(&path)).unwrap(), "the file is read-only again");
    assert_eq!(std::fs::read(a.local_path(&path)).unwrap(), b"v2", "the newer version is local");
}

#[test]
fn a_free_lease_on_an_edited_check_out_is_taken_back() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/F.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();
    a.check_out(&path).unwrap();
    write(&a, &path, b"a's edits");

    s.drop_lease(&item.id);
    assert_eq!(a.renew_leases(), vec![Renewal::TakenBack(path.clone())]);
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, designer(), "the lease is back here");
    assert_eq!(std::fs::read(a.local_path(&path)).unwrap(), b"a's edits", "the edits are kept");
    assert!(!is_read_only(&a.local_path(&path)).unwrap(), "the edited file stays writable");
}

#[test]
fn audit_since_starts_at_now_and_then_lists_new_rows() {
    let s = MemoryServer::new();
    let item = s.add(&p("Audit/G.sc"), b"g", &designer(), &[]).unwrap();
    s.check_out(&item.id, &designer()).unwrap();

    let now = s.audit_since(None).unwrap();
    assert!(now.rows.is_empty(), "a watch that starts now reads no old rows");

    s.release(&item.id, &designer()).unwrap();
    s.check_out(&item.id, &designer()).unwrap();
    let page = s.audit_since(Some(now.next)).unwrap();
    let actions: Vec<&str> = page.rows.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["item.undo_checkout", "item.checkout"]);
    assert!(page.rows.iter().all(|r| r.item.as_deref() == Some(item.id.as_str())));
    assert!(!page.more);
    assert!(s.audit_since(Some(page.next)).unwrap().rows.is_empty(), "the cursor moved past the rows");
}

#[test]
fn a_forced_release_ends_only_the_same_accounts_lease() {
    let s = MemoryServer::new();
    let item = s.add(&p("Audit/H.sc"), b"h", &designer(), &[]).unwrap();
    s.lease_as(&item.id, &designer());
    s.release_forced(&item.id, &designer_pc2()).unwrap();
    assert!(s.item(&item.id).unwrap().lease.is_none(), "the same account ends its lease from another computer");

    s.lease_as(&item.id, &engineer());
    assert!(matches!(s.release_forced(&item.id, &designer()), Err(ServerError::LeasedByOther(_))));
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, engineer());
}

/// A lock convention that says every document is open in a program, as a program with the file
/// open would.
struct AlwaysOpen;

impl pdm_agent_core::lock::LockConvention for AlwaysOpen {
    fn lock_for(&self, d: &std::path::Path) -> std::path::PathBuf {
        d.with_file_name(format!("{}.lck", d.file_name().unwrap().to_string_lossy()))
    }
    fn document_for(&self, _lock_file: &std::path::Path) -> Option<std::path::PathBuf> {
        None
    }
    fn read(&self, _lock_file: &std::path::Path) -> pdm_agent_core::lock::LockState {
        let now = pdm_agent_core::lock::now_secs();
        pdm_agent_core::lock::LockState::Held(pdm_agent_core::lock::LockInfo {
            user: "pe".into(),
            host: "PE-PC".into(),
            app: "TestCAD".into(),
            opened: now,
            refreshed: now,
            stale_after: 180,
            pid: None,
        })
    }
}

#[test]
fn an_open_document_is_taken_back_not_ended() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/I.sc");
    write(&a, &path, b"v1");
    // The file is added before the program has it open: an add of an open file is refused.
    let item = a.add(&path).unwrap();
    let locks: Vec<Arc<dyn pdm_agent_core::lock::LockConvention>> = vec![Arc::new(AlwaysOpen)];
    a.set_lock_conventions(locks);
    a.check_out(&path).unwrap();

    // The portal undid the check-out. The file is open in a program, so the check-out is not ended.
    s.drop_lease(&item.id);
    assert_eq!(a.renew_leases(), vec![Renewal::TakenBack(path.clone())]);
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, designer(), "the lease is back here");
    assert!(a.state().get(&path).unwrap().checked_out, "the record is checked out here");
    assert_eq!(std::fs::read(a.local_path(&path)).unwrap(), b"v1", "the local copy is unchanged");
    assert!(!is_read_only(&a.local_path(&path)).unwrap(), "the file stays writable");
    let err = a.end_check_out_here(&path).unwrap_err();
    assert!(err.to_string().contains("is open in a program"), "{err}");
}

#[test]
fn a_missing_file_is_taken_back_not_ended() {
    let s = MemoryServer::new();
    let root = tempfile::tempdir().unwrap();
    let mut a = Workspace::open(root.path(), &s, designer()).unwrap();
    let path = p("Lease/J.sc");
    write(&a, &path, b"v1");
    let item = a.add(&path).unwrap();
    a.check_out(&path).unwrap();

    // The file is gone, as it can be during an editor's atomic save.
    set_read_only(&a.local_path(&path), false).unwrap();
    std::fs::remove_file(a.local_path(&path)).unwrap();
    s.drop_lease(&item.id);
    assert_eq!(a.renew_leases(), vec![Renewal::TakenBack(path.clone())]);
    assert_eq!(s.item(&item.id).unwrap().lease.unwrap().holder, designer(), "the lease is back here");
    assert!(a.state().get(&path).unwrap().checked_out, "the record is checked out here");
    assert_eq!(std::fs::read(a.local_path(&path)).unwrap(), b"v1", "the latest version is local again");
}
