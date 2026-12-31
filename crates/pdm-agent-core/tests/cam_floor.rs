//! The shop floor (decided 2026-11-25): floor staff are viewers; they pull the programs the PE
//! released; a floor edit stays on the floor (logged with its lines, never sent as the program). With
//! the development server answering as a viewer:
//! CAM building and posting are refused before anything happens; only released programs are seen
//! and pulled, byte for byte and read-only; a pulled copy changed here is noticed and never
//! overwritten without `replace`; a withdrawn release and a newer release of the job are reported.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{
    CamError, CamRecords, PulledState, SetupSheetPull, check_job, post_job, pull_program,
    pull_router_setup_sheet, pulled_status, push_to_cam, refresh_pinned, withdrawn_pulls,
};
use pdm_agent_core::fsutil::set_read_only;
use pdm_agent_core::hash::sha256_bytes;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, CamRecord, Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn floor() -> Holder {
    Holder { user: "floor".into(), host: "ROUTER-PC".into() }
}

/// A posted program's record on the server, as the PE's agent would have sent it.
fn posted(server: &MemoryServer, job: &str, name: &str, bytes: &[u8]) -> String {
    let id = CamRecord::new_id();
    let record = CamRecord {
        id: id.clone(),
        event: CamEvent::Posted { program: format!("{}/{name}", job.rsplit_once('/').unwrap().0), sha256: sha256_bytes(bytes), size: bytes.len() as u64, router_sheet: None },
        job: p(job),
        piece: None,
        posts: Vec::new(),
        machines: vec!["Router.mch".into()],
        connector: "camcraft".into(),
        connector_version: "0.26.0".into(),
        shop_checked: true,
        warnings: Vec::new(),
        workstation: "PE-PC".into(),
        at: 1_795_600_000,
    };
    server.record_cam(&record, Some(bytes)).unwrap();
    id
}

#[test]
fn a_viewer_is_refused_cam_work_before_anything_happens() {
    let (root, server) = (tempfile::tempdir().unwrap(), MemoryServer::new());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let mut reg = Registry::new(Vec::new());
    server.set_role(Some("viewer"));
    let refused = |e: CamError| matches!(&e, CamError::NotAllowed(why) if why.contains("for editors (the PE)") && why.contains("cam-pull"));
    assert!(refused(push_to_cam(&ws, &mut reg, &p("CAM"), &p("A/Cube.obj"), None, None).unwrap_err()));
    assert!(refused(post_job(&ws, &mut reg, None, &p("CAM/A/Cube/Cube.camproj"), &root.path().join("x.sbp"), None, None).unwrap_err()));
    assert!(refused(refresh_pinned(&ws, &mut reg, &p("A/Cube.obj")).unwrap_err()));
    assert!(refused(check_job(&ws, &mut reg, &p("Shop"), &p("CAM/A/Cube/Cube.camproj"), None).unwrap_err()));
    assert!(!root.path().join("x.sbp").exists());
    // An editor (the PE) gets past the role check (to the next refusal: no such piece).
    server.set_role(Some("editor"));
    assert!(matches!(push_to_cam(&ws, &mut reg, &p("CAM"), &p("A/Cube.obj"), None, None).unwrap_err(), CamError::NotInPdm(_)));
}

#[test]
fn the_floor_pulls_released_programs_and_notices_floor_edits_withdrawals_and_newer_releases() {
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let job = "CAM/A/Cube/Cube.camproj";
    let first = posted(&server, job, "Cube.sbp", b"G0 X0 ; first");
    let test_post = posted(&server, job, "Cube-test.sbp", b"G0 X9 ; a test post");
    server.set_role(Some("viewer"));
    assert!(server.cam_programs(None).unwrap().is_empty(), "nothing released yet: the floor sees nothing");
    let dest = floor_dir.path().join("Cube.sbp");
    assert!(pull_program(&ws, &first, &dest, false).is_err(), "an unreleased program isn't pulled");
    assert!(!dest.exists());

    server.set_released(&first, true).unwrap();
    assert_eq!(server.cam_programs(None).unwrap().iter().map(|p| p.id.clone()).collect::<Vec<_>>(), std::slice::from_ref(&first), "the test post stays hidden");
    let pulled = pull_program(&ws, &first, &dest, false).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X0 ; first");
    assert!(std::fs::metadata(&dest).unwrap().permissions().readonly(), "pulled read-only");
    assert_eq!(pulled.record, first);
    let state = |ws: &Workspace| pulled_status(ws).unwrap()[0].1.clone();
    assert_eq!(state(&ws), [PulledState::AsReleased]);
    assert!(pull_program(&ws, &first, &dest, false).is_ok(), "pulling again over its own unchanged copy is fine");

    // A one-time change on the floor: noticed, kept, never overwritten without `replace`.
    set_read_only(&dest, false).unwrap();
    std::fs::write(&dest, b"G0 X0 ; feed slowed on the floor").unwrap();
    assert_eq!(state(&ws), [PulledState::ChangedHere]);
    let e = pull_program(&ws, &first, &dest, false).unwrap_err();
    assert!(e.to_string().contains("changed on this PC") && e.to_string().contains("--replace"), "{e}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X0 ; feed slowed on the floor");
    pull_program(&ws, &first, &dest, true).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X0 ; first");
    assert_eq!(state(&ws), [PulledState::AsReleased]);

    // The PE releases a newer program for the job, then withdraws the first.
    server.set_released(&test_post, true).unwrap();
    assert!(matches!(&state(&ws)[..], [PulledState::NewerRelease(p)] if p.id == test_post));
    server.set_released(&first, false).unwrap();
    assert!(matches!(&state(&ws)[..], [PulledState::NoLongerReleased(_)]), "{:?}", state(&ws));

    // A file the agent didn't pull isn't overwritten without `replace`.
    let other = floor_dir.path().join("Cube-test.sbp");
    std::fs::write(&other, b"someone's own file").unwrap();
    let e = pull_program(&ws, &test_post, &other, false).unwrap_err();
    assert!(e.to_string().contains("didn't pull it"), "{e}");
    pull_program(&ws, &test_post, &other, true).unwrap();
    assert_eq!(std::fs::read(&other).unwrap(), b"G0 X9 ; a test post");
    assert_eq!(CamRecords::load(root.path()).unwrap().pulled.len(), 2);
}

/// What the always-running agent warns about: pulled copies still here whose program was
/// withdrawn, for a viewer (who can't see it any more) and an editor (who sees it withdrawn);
/// not a copy that is gone, and nothing while it is released.
#[test]
fn withdrawn_programs_with_a_copy_here_are_found() {
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let job = "CAM/A/Cube/Cube.camproj";
    let (kept, gone) = (posted(&server, job, "Cube.sbp", b"G0 X1"), posted(&server, job, "Cube-2.sbp", b"G0 X2"));
    server.set_released(&kept, true).unwrap();
    server.set_released(&gone, true).unwrap();
    server.set_role(Some("viewer"));
    pull_program(&ws, &kept, &floor_dir.path().join("Cube.sbp"), false).unwrap();
    let gone_file = floor_dir.path().join("Cube-2.sbp");
    pull_program(&ws, &gone, &gone_file, false).unwrap();
    set_read_only(&gone_file, false).unwrap();
    std::fs::remove_file(&gone_file).unwrap();
    assert!(withdrawn_pulls(&ws).unwrap().is_empty(), "both released");
    server.set_released(&kept, false).unwrap();
    server.set_released(&gone, false).unwrap();
    let found = withdrawn_pulls(&ws).unwrap();
    assert_eq!(found.iter().map(|(p, s)| (p.record.clone(), s.clone())).collect::<Vec<_>>(), [(kept.clone(), "withdrawn".to_string())], "the gone copy isn't warned about");
    server.set_role(Some("editor"));
    assert_eq!(withdrawn_pulls(&ws).unwrap()[0].1, "withdrawn", "an editor sees it withdrawn too");
}

/// The name a record carries (or an MCP client gives) can't point outside the floor folder.
#[test]
fn only_plain_file_names_go_in_the_floor_folder() {
    for good in ["Cube.sbp", " Cube-2.nc ", "plate v2.tap"] {
        assert!(pdm_agent_core::cam::plain_program_name(good).is_ok(), "{good}");
    }
    for bad in ["", "..", ".hidden.sbp", "D:x.sbp", "../x.sbp", "sub/x.sbp", "sub\\x.sbp", "noextension", "x.", "a\u{7}.sbp", &"x".repeat(121)] {
        assert!(pdm_agent_core::cam::plain_program_name(bad).is_err(), "{bad:?}");
    }
}


/// The changed lines between two programs: removed lines with their old numbers, added lines with
/// their new ones; tabs kept, line ends ignored; too many to list gives the counts only.
#[test]
fn the_lines_a_floor_edit_changed() {
    use pdm_agent_core::cam::line_diff;
    let d = line_diff(b"G0 X0\r\nMS,2.0\r\nJ2,1,1\r\n", b"G0 X0\nMS,1.5\t' slowed\nJ2,1,1\n");
    let shown: Vec<String> = d.lines.clone().unwrap().iter().map(|l| format!("{}{} {}", l.op, l.at, l.text)).collect();
    assert_eq!(shown, ["-2 MS,2.0", "+2 MS,1.5\t' slowed"]);
    assert_eq!((d.added, d.removed), (1, 1));
    let d = line_diff(b"a\nb\nc\n", b"a\nb\nx\ny\nc\n");
    assert_eq!(d.lines.unwrap().iter().map(|l| format!("{}{}", l.op, l.at)).collect::<Vec<_>>(), ["+3", "+4"]);
    let d = line_diff(b"a\nb\nc\nd\n", b"a\nd\n");
    assert_eq!((d.added, d.removed), (0, 2));
    assert_eq!(line_diff(b"same\n", b"same\n").lines.unwrap(), []);
    let big_old: String = (0..3000).map(|i| format!("old {i}\n")).collect();
    let big_new: String = (0..3000).map(|i| format!("new {i}\n")).collect();
    let d = line_diff(big_old.as_bytes(), big_new.as_bytes());
    assert!(d.lines.is_none() && d.note.contains("too large to list") && d.added == 3000 && d.removed == 3000, "{d:?}");
}

/// A floor edit (decided 2026-11-25): logged once per edited state, after the file settles, with
/// the lines changed; recorded on the server for the PE, never the edited program; an edit after
/// a withdrawal is still logged; without the program as pulled, the lines aren't listed.
#[test]
fn floor_edits_are_logged_once_each_and_recorded_for_the_pe() {
    use pdm_agent_core::cam::{log_floor_edits, send_cam_records};
    use std::time::Duration;
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let id = posted(&server, "CAM/A/Cube/Cube.camproj", "Cube.sbp", b"G0 X0\nMS,2.0\nJ2,1,1\n");
    server.set_released(&id, true).unwrap();
    server.set_role(Some("viewer"));
    let dest = floor_dir.path().join("Cube.sbp");
    pull_program(&ws, &id, &dest, false).unwrap();
    assert!(log_floor_edits(&ws, Duration::ZERO).unwrap().is_empty(), "nothing changed");

    set_read_only(&dest, false).unwrap();
    std::fs::write(&dest, b"G0 X0\nMS,1.5\nJ2,1,1\n").unwrap();
    assert!(log_floor_edits(&ws, Duration::from_secs(3600)).unwrap().is_empty(), "just saved: not logged until it settles");
    let found = log_floor_edits(&ws, Duration::ZERO).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].added, found[0].removed, found[0].listed), (Some(1), Some(1), true));
    let lines = std::fs::read_to_string(&found[0].lines_file).unwrap();
    assert!(lines.contains("-      2  MS,2.0") && lines.contains("+      2  MS,1.5"), "{lines}");
    assert!(found[0].log_line("ROUTER-PC").contains("the program isn't sent"));
    assert!(log_floor_edits(&ws, Duration::ZERO).unwrap().is_empty(), "the same edited state is logged once");

    let sent = send_cam_records(&ws).unwrap();
    assert_eq!((sent.sent, sent.refused.len()), (1, 0), "{sent:?}");
    let kept = server.cam_records();
    match &kept.last().unwrap().event {
        CamEvent::FloorEdit { program_record, lines, sha256_before, .. } => {
            assert_eq!(program_record, &id);
            assert_eq!(sha256_before, &sha256_bytes(b"G0 X0\nMS,2.0\nJ2,1,1\n"));
            assert_eq!(lines.as_ref().unwrap().len(), 2);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.cam_program_bytes(&id).unwrap(), b"G0 X0\nMS,2.0\nJ2,1,1\n", "the program on the server is unchanged");

    // Withdrawn, then edited again: still logged (the copy is still here).
    server.set_released(&id, false).unwrap();
    std::fs::write(&dest, b"G0 X0\nMS,1.0\nJ2,1,1\n").unwrap();
    assert_eq!(log_floor_edits(&ws, Duration::ZERO).unwrap().len(), 1);
    // Without the program as pulled (and the server no longer showing it): counts unknown, said so.
    std::fs::remove_dir_all(root.path().join(".pdm-agent").join("cam-pulled")).unwrap();
    std::fs::write(&dest, b"G0 X0\nMS,0.5\nJ2,1,1\n").unwrap();
    let found = log_floor_edits(&ws, Duration::ZERO).unwrap();
    assert!(found[0].added.is_none() && !found[0].listed && found[0].note.contains("wasn't at hand"), "{:?}", found[0]);
    assert_eq!(send_cam_records(&ws).unwrap().sent, 2, "both later edits recorded");
}

/// Two jobs can post a program with the same file name. The floor file holds one of them: a pull
/// of the other job is refused (naming both jobs) unless `replace`, and the refusal changes
/// nothing: the bytes and the record still belong to the first job.
#[test]
fn another_jobs_program_is_refused_on_the_floor_unless_replaced() {
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let (cube, bolt) = (posted(&server, "CAM/A/Cube/Cube.camproj", "Sheet 1.sbp", b"G0 X1 ; cube"), posted(&server, "CAM/A/Bolt/Bolt.camproj", "Sheet 1.sbp", b"G0 X2 ; bolt"));
    server.set_released(&cube, true).unwrap();
    server.set_released(&bolt, true).unwrap();
    server.set_role(Some("viewer"));
    let dest = floor_dir.path().join("Sheet 1.sbp");
    pull_program(&ws, &cube, &dest, false).unwrap();

    let e = pull_program(&ws, &bolt, &dest, false).unwrap_err().to_string();
    assert!(e.contains("CAM/A/Cube/Cube.camproj") && e.contains("CAM/A/Bolt/Bolt.camproj"), "{e}");
    assert!(e.contains("--replace") && e.contains("another name"), "{e}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X1 ; cube");
    let records = CamRecords::load(root.path()).unwrap();
    assert_eq!(records.pulled.len(), 1);
    assert_eq!(records.pulled[0].job, "CAM/A/Cube/Cube.camproj");

    let pulled = pull_program(&ws, &bolt, &dest, true).unwrap();
    assert_eq!(pulled.job, "CAM/A/Bolt/Bolt.camproj");
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X2 ; bolt");
    let records = CamRecords::load(root.path()).unwrap();
    assert_eq!(records.pulled.len(), 1);
    assert_eq!(records.pulled[0].job, "CAM/A/Bolt/Bolt.camproj");
}

/// A newer release of the same job replaces the copy its earlier release left at the same file,
/// with no refusal, because the copy is unchanged and of the same job.
#[test]
fn a_newer_release_of_the_same_job_replaces_its_own_pull() {
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let job = "CAM/A/Cube/Cube.camproj";
    let (old, new) = (posted(&server, job, "Cube.sbp", b"G0 X1 ; old"), posted(&server, job, "Cube.sbp", b"G0 X1 ; new"));
    server.set_released(&old, true).unwrap();
    server.set_role(Some("viewer"));
    let dest = floor_dir.path().join("Cube.sbp");
    pull_program(&ws, &old, &dest, false).unwrap();
    server.set_released(&new, true).unwrap();
    let pulled = pull_program(&ws, &new, &dest, false).unwrap();
    assert_eq!(pulled.record, new);
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X1 ; new");
    let records = CamRecords::load(root.path()).unwrap();
    assert_eq!(records.pulled.len(), 1);
    assert_eq!(records.pulled[0].record, new);
}

/// The setup sheet of the sheet `Sheet 1 0b9e`, as the PDM holds it.
const SHEET: &str = "CAM/Nests/Panels/Sheet 1 0b9e-setup.md";

/// A router stage job of the sheet `Sheet 1 0b9e`.
fn router_job(stage: &str) -> String {
    format!("CAM/Nests/Panels/Sheet 1 0b9e-{stage}.camproj")
}

#[test]
fn a_router_program_brings_its_setup_sheet_beside_it() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let floor_dir = tempfile::tempdir().unwrap();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let sheet_bytes = b"# Setup\n1. Mount the sheet.\n";
    server.add(&p(SHEET), sheet_bytes, &floor(), &[]).unwrap();
    let mount = posted(
        &server,
        &router_job("1-mount"),
        "Sheet 1 0b9e-1.sbp",
        b"G0 X1",
    );
    let outside = posted(
        &server,
        &router_job("3-outside"),
        "Sheet 1 0b9e-3.sbp",
        b"G0 X3",
    );
    server.set_released(&mount, true).unwrap();
    server.set_released(&outside, true).unwrap();
    server.set_role(Some("viewer"));

    let dir = floor_dir.path().join("Panels");
    pull_program(&ws, &mount, &dir.join("Sheet 1 0b9e-1.sbp"), false).unwrap();
    let first = server.cam_program(&mount).unwrap();
    let sheet = dir.join("Sheet 1 0b9e-setup.md");
    let pulled = Some(SetupSheetPull::Pulled(sheet.clone()));
    assert_eq!(
        pull_router_setup_sheet(&ws, &first, &dir, false).unwrap(),
        pulled
    );
    assert_eq!(std::fs::read(&sheet).unwrap(), sheet_bytes);
    assert!(
        std::fs::metadata(&sheet).unwrap().permissions().readonly(),
        "the setup sheet is read-only"
    );

    pull_program(&ws, &outside, &dir.join("Sheet 1 0b9e-3.sbp"), false).unwrap();
    let third = server.cam_program(&outside).unwrap();
    assert_eq!(
        pull_router_setup_sheet(&ws, &third, &dir, false).unwrap(),
        pulled
    );
    assert_eq!(std::fs::read(&sheet).unwrap(), sheet_bytes);
}

#[test]
fn a_plain_program_brings_no_setup_sheet() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let floor_dir = tempfile::tempdir().unwrap();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let cube = posted(&server, "CAM/Jobs/Cube.camproj", "Cube.sbp", b"G0 X0");
    server.set_released(&cube, true).unwrap();
    server.set_role(Some("viewer"));
    let program = server.cam_program(&cube).unwrap();
    pull_program(&ws, &cube, &floor_dir.path().join("Cube.sbp"), false).unwrap();
    assert_eq!(
        pull_router_setup_sheet(&ws, &program, floor_dir.path(), false).unwrap(),
        None
    );
    assert!(!floor_dir.path().join("Cube-setup.md").exists());
}

#[test]
fn a_missing_setup_sheet_leaves_the_program_pulled_with_a_note() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let floor_dir = tempfile::tempdir().unwrap();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let mount = posted(
        &server,
        &router_job("1-mount"),
        "Sheet 1 0b9e-1.sbp",
        b"G0 X1",
    );
    server.set_released(&mount, true).unwrap();
    server.set_role(Some("viewer"));
    let program = server.cam_program(&mount).unwrap();
    let dest = floor_dir.path().join("Sheet 1 0b9e-1.sbp");
    pull_program(&ws, &mount, &dest, false).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X1");
    match pull_router_setup_sheet(&ws, &program, floor_dir.path(), false).unwrap() {
        Some(SetupSheetPull::Note(note)) => {
            assert!(note.contains("Sheet 1 0b9e-setup.md"), "{note}");
        }
        other => panic!("expected a note, got {other:?}"),
    }
    assert!(!floor_dir.path().join("Sheet 1 0b9e-setup.md").exists());
}

#[test]
fn a_different_setup_sheet_on_the_floor_is_replaced_only_when_asked() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let floor_dir = tempfile::tempdir().unwrap();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    server
        .add(&p(SHEET), b"server sheet", &floor(), &[])
        .unwrap();
    let mount = posted(
        &server,
        &router_job("1-mount"),
        "Sheet 1 0b9e-1.sbp",
        b"G0 X1",
    );
    server.set_released(&mount, true).unwrap();
    server.set_role(Some("viewer"));
    let program = server.cam_program(&mount).unwrap();
    pull_program(
        &ws,
        &mount,
        &floor_dir.path().join("Sheet 1 0b9e-1.sbp"),
        false,
    )
    .unwrap();
    let sheet = floor_dir.path().join("Sheet 1 0b9e-setup.md");
    std::fs::write(&sheet, b"the floor's own sheet").unwrap();

    match pull_router_setup_sheet(&ws, &program, floor_dir.path(), false).unwrap() {
        Some(SetupSheetPull::Note(note)) => {
            assert!(note.contains("--replace"), "{note}");
        }
        other => panic!("expected a note, got {other:?}"),
    }
    assert_eq!(std::fs::read(&sheet).unwrap(), b"the floor's own sheet");

    let replaced = pull_router_setup_sheet(&ws, &program, floor_dir.path(), true).unwrap();
    assert_eq!(replaced, Some(SetupSheetPull::Pulled(sheet.clone())));
    assert_eq!(std::fs::read(&sheet).unwrap(), b"server sheet");
}

#[test]
fn an_unreleased_program_brings_no_setup_sheet() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let floor_dir = tempfile::tempdir().unwrap();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    server
        .add(&p(SHEET), b"server sheet", &floor(), &[])
        .unwrap();
    let mount = posted(
        &server,
        &router_job("1-mount"),
        "Sheet 1 0b9e-1.sbp",
        b"G0 X1",
    );
    // The PE (an editor) reads the unreleased record; the floor never sees it.
    server.set_role(Some("editor"));
    let program = server.cam_program(&mount).unwrap();
    assert!(pull_router_setup_sheet(&ws, &program, floor_dir.path(), false).is_err());
    assert!(!floor_dir.path().join("Sheet 1 0b9e-setup.md").exists());
}

/// A pull that fails while it writes leaves the floor file as it was: read-only, with its bytes,
/// and no record. The name is 250 bytes: the file fits, but its temp file's name does not.
#[test]
fn a_failed_pull_leaves_the_program_on_the_floor_read_only() {
    let (root, server, floor_dir) = (tempfile::tempdir().unwrap(), MemoryServer::new(), tempfile::tempdir().unwrap());
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    let id = posted(&server, "CAM/A/Cube/Cube.camproj", "Cube.sbp", b"G0 X1 ; new");
    server.set_released(&id, true).unwrap();
    server.set_role(Some("viewer"));
    let dest = floor_dir.path().join(format!("{}.sbp", "a".repeat(246)));
    std::fs::write(&dest, b"G0 X0 ; old").unwrap();
    set_read_only(&dest, true).unwrap();

    let err = pull_program(&ws, &id, &dest, true).unwrap_err();
    assert!(matches!(err, CamError::Io(_)), "{err}");
    assert!(err.to_string().contains(&dest.display().to_string()), "{err}");
    assert!(err.to_string().contains("could not write"), "{err}");
    assert!(std::fs::metadata(&dest).unwrap().permissions().readonly(), "still read-only");
    assert_eq!(std::fs::read(&dest).unwrap(), b"G0 X0 ; old");
    assert_eq!(std::fs::read_dir(floor_dir.path()).unwrap().count(), 1);
    assert!(CamRecords::load(root.path()).unwrap().pulled.is_empty());
}

/// A setup sheet whose write fails leaves the sheet on the floor as it was: read-only, with its
/// bytes. Its path is 4088 bytes: Linux allows 4095, but the path of its temp file is longer.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_pull_leaves_the_setup_sheet_read_only() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let ws = Workspace::open(root.path(), &server, floor()).unwrap();
    server.add(&p(SHEET), b"server sheet", &floor(), &[]).unwrap();
    let mount = posted(&server, &router_job("1-mount"), "Sheet 1 0b9e-1.sbp", b"G0 X1");
    server.set_released(&mount, true).unwrap();
    server.set_role(Some("viewer"));
    let program = server.cam_program(&mount).unwrap();

    // A folder path of 4066 bytes, so the sheet's path (4066 + "/" + 21 bytes) is 4088 bytes.
    // Names of 200 bytes, then one last name of the length that is needed.
    const DIR_LEN: usize = 4066;
    let floor_dir = tempfile::tempdir().unwrap();
    let mut dir = floor_dir.path().to_path_buf();
    let mut remaining = DIR_LEN - dir.as_os_str().len();
    while remaining > 202 {
        dir.push("d".repeat(200));
        remaining -= 201;
    }
    dir.push("e".repeat(remaining - 1));
    assert_eq!(dir.as_os_str().len(), DIR_LEN);
    std::fs::create_dir_all(&dir).unwrap();

    let sheet = dir.join("Sheet 1 0b9e-setup.md");
    assert!((4085..=4090).contains(&sheet.as_os_str().len()), "{}", sheet.as_os_str().len());
    std::fs::write(&sheet, b"the floor's own sheet").unwrap();
    set_read_only(&sheet, true).unwrap();

    let err = pull_router_setup_sheet(&ws, &program, &dir, true).unwrap_err();
    assert!(matches!(err, CamError::Io(_)), "{err}");
    assert!(err.to_string().contains(&sheet.display().to_string()), "{err}");
    assert!(err.to_string().contains("could not write"), "{err}");
    assert!(std::fs::metadata(&sheet).unwrap().permissions().readonly(), "still read-only");
    assert_eq!(std::fs::read(&sheet).unwrap(), b"the floor's own sheet");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    floor_dir.close().unwrap();
}
