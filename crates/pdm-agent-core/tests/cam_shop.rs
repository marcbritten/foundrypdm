//! Shop files under the PDM, with a fake CAM connector: a job is built and posted only when the
//! template and every post it reads are the PDM's checked-in, current shop files; a swapped,
//! edited, outdated or foreign post is refused; a post changed while a program is written spoils
//! the program; every program is recorded with the versions that wrote it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamError, CamRecords, CamSend, post_job, push_sheet_to_cam, push_to_cam, refresh_pinned, send_cam_records, shop_news};
use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus, Operation};
use pdm_agent_core::fsutil::set_read_only;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, CamRecord, Holder, Item, Lease, Link, MemoryServer, Server, ServerError, Version};
use pdm_agent_core::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// A file the fake CAM program writes while it posts, and what it writes.
type MidPost = Arc<Mutex<Option<(PathBuf, Vec<u8>)>>>;

/// Every call the fake CAM program had, with its arguments.
type Seen = Arc<Mutex<Vec<(Operation, Value)>>>;

/// A CAM program: builds by writing a file, answers `cam_job_files` with what the test sets,
/// posts by writing a program (and, when told, changes a file meanwhile).
struct ShopCam {
    info: ConnectorInfo,
    template: PathBuf,
    files: Arc<Mutex<Value>>,
    offers_files: bool,
    during_post: MidPost,
    seen: Seen,
    repointed: Arc<Mutex<Value>>,
}

impl Connector for ShopCam {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }
    fn operations(&mut self) -> BTreeSet<Operation> {
        let mut ops: BTreeSet<Operation> = [Operation::CamBuildJob, Operation::CamBuildSheetJob, Operation::CamPost].into_iter().collect();
        if self.offers_files {
            ops.insert(Operation::CamJobFiles);
        }
        ops
    }
    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }
    fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
        self.seen.lock().unwrap().push((op, args.clone()));
        match op {
            Operation::CamBuildJob => {
                std::fs::write(args["job"].as_str().unwrap(), b"a job").unwrap();
                Ok(json!({"template": self.template.display().to_string(), "repointed": self.repointed.lock().unwrap().clone()}))
            }
            Operation::CamBuildSheetJob => {
                let job = args["plan"]["job"].as_str().unwrap();
                let dxf = args["plan"]["dxf"].as_str().unwrap();
                assert!(std::path::Path::new(dxf).is_file(), "the agent passes the sheet's local file");
                std::fs::create_dir_all(std::path::Path::new(job).parent().unwrap()).unwrap();
                if args["plan"]["mode"].as_str() == Some("router_3_stage") {
                    // One program per stage the plan uses, in run order, each at its stage file.
                    let (sha, _) = pdm_agent_core::hash::sha256_file(std::path::Path::new(dxf)).unwrap();
                    let paths = pdm_agent_core::cam::router_job_paths(std::path::Path::new(job)).unwrap();
                    let kinds: Vec<&str> = args["plan"]["operations"].as_array().unwrap().iter().map(|op| op["kind"].as_str().unwrap()).collect();
                    let mut programs = Vec::new();
                    for (stage, of_stage) in [
                        (0usize, vec!["mount_holes"]),
                        (1, vec!["holes", "pocket", "inside_cut_out"]),
                        (2, vec!["cut_out"]),
                    ] {
                        if !of_stage.iter().any(|k| kinds.contains(k)) {
                            continue;
                        }
                        std::fs::write(&paths[stage], b"a router job").unwrap();
                        let number = programs.len() + 1;
                        programs.push(json!({
                            "job": paths[stage].display().to_string(),
                            "stage": number,
                            "router_sheet": {"nest_id": "nest-1", "sheet_index": 0, "stage": number},
                            "sheet_dxf_sha256": sha,
                            "template": self.template.display().to_string(),
                            "operations": [],
                        }));
                    }
                    return Ok(json!({"programs": programs, "setup_sheet": "# Router programs\n\n1. Run program 1.\n"}));
                }
                std::fs::write(job, b"a sheet job").unwrap();
                Ok(json!({"template": self.template.display().to_string(), "camcraft": "0.26.0", "repointed": self.repointed.lock().unwrap().clone(),
                    "operations": [{"name": "Holes 1", "depth_source": "model"}, {"name": "Cut out 1", "hold": "vacuum"}]}))
            }
            Operation::CamJobFiles => Ok(self.files.lock().unwrap().clone()),
            Operation::CamPost => {
                if let Some((file, bytes)) = self.during_post.lock().unwrap().take() {
                    set_read_only(&file, false).unwrap();
                    std::fs::write(&file, bytes).unwrap();
                }
                let out = args["out"].as_str().unwrap();
                std::fs::write(out, b"G0 X0 Y0").unwrap();
                Ok(json!({"posted": out}))
            }
            other => panic!("{other} wasn't expected"),
        }
    }
}

/// The development server, with `item` failing as unreachable when `down` is set, and CAM
/// records refused as unreachable when `records_down` is, and a Built record answered with no route
/// (1) or not found (2) when `built_refusal` is set.
struct Flaky {
    inner: MemoryServer,
    down: AtomicBool,
    records_down: AtomicBool,
    built_refusal: AtomicU8,
}

impl Server for Flaky {
    fn item(&self, id: &str) -> pdm_agent_core::server::Result<Item> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ServerError::Unavailable("connection refused".into()));
        }
        self.inner.item(id)
    }
    fn find(&self, path: &ProjectPath) -> pdm_agent_core::server::Result<Option<Item>> {
        self.inner.find(path)
    }
    fn version_of(&self, item: &str, id: &str) -> pdm_agent_core::server::Result<Version> {
        self.inner.version_of(item, id)
    }
    fn download(&self, version: &str) -> pdm_agent_core::server::Result<Vec<u8>> {
        self.inner.download(version)
    }
    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> pdm_agent_core::server::Result<Item> {
        self.inner.add(path, bytes, by, links)
    }
    fn check_out(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<Lease> {
        self.inner.check_out(item, holder)
    }
    fn release(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<()> {
        self.inner.release(item, holder)
    }
    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep: bool) -> pdm_agent_core::server::Result<Version> {
        self.inner.check_in(item, base, bytes, holder, links, keep)
    }
    fn items(&self) -> pdm_agent_core::server::Result<Vec<Item>> {
        self.inner.items()
    }
    fn versions(&self, item: &str) -> pdm_agent_core::server::Result<Vec<Version>> {
        self.inner.versions(item)
    }
    fn record_cam(&self, record: &CamRecord, program: Option<&[u8]>) -> pdm_agent_core::server::Result<bool> {
        if self.records_down.load(Ordering::SeqCst) {
            return Err(ServerError::Unavailable("connection refused".into()));
        }
        if matches!(record.event, CamEvent::Built { .. }) {
            match self.built_refusal.load(Ordering::SeqCst) {
                1 => return Err(ServerError::NoRoute("POST /cam-projects".into())),
                2 => return Err(ServerError::NotFound("not found: CAM project".into())),
                _ => {}
            }
        }
        self.inner.record_cam(record, program)
    }
}

/// The full path of the machine file CamCraft reports: a drive path on Windows, else a Unix path.
fn machine_label() -> &'static str {
    if cfg!(windows) { "C:/Shop/router.mch" } else { "/srv/Shop/router.mch" }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "pe".into(), host: "PC3".into() }
}

fn lead() -> Holder {
    Holder { user: "cam-lead".into(), host: "PC1".into() }
}

struct Bed {
    root: tempfile::TempDir,
    server: Flaky,
    files: Arc<Mutex<Value>>,
    during_post: MidPost,
    seen: Seen,
    repointed: Arc<Mutex<Value>>,
}

impl Bed {
    fn new() -> Bed {
        Bed {
            root: tempfile::tempdir().unwrap(),
            server: Flaky { inner: MemoryServer::new(), down: AtomicBool::new(false), records_down: AtomicBool::new(false), built_refusal: AtomicU8::new(0) },
            files: Arc::new(Mutex::new(Value::Null)),
            during_post: Arc::new(Mutex::new(None)),
            seen: Arc::new(Mutex::new(Vec::new())),
            repointed: Arc::new(Mutex::new(json!([]))),
        }
    }

    fn local(&self, path: &str) -> PathBuf {
        p(path).to_local(self.root.path())
    }

    fn registry(&self, template: &str, offers_files: bool) -> Registry {
        Registry::new(vec![Box::new(ShopCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            template: self.local(template),
            files: Arc::clone(&self.files),
            offers_files,
            during_post: Arc::clone(&self.during_post),
            seen: Arc::clone(&self.seen),
            repointed: Arc::clone(&self.repointed),
        })])
    }

    /// The arguments of the last `op` call, if there was one.
    fn last(&self, op: Operation) -> Option<Value> {
        self.seen.lock().unwrap().iter().rev().find(|(o, _)| *o == op).map(|(_, a)| a.clone())
    }

    /// A path on another computer, under its own local root: `<elsewhere>/OtherPC/PDM/<path>`.
    fn elsewhere(&self, path: &str) -> String {
        let mut f = self.root.path().parent().unwrap().join("OtherPC").join("PDM");
        for part in path.split('/') {
            f = f.join(part);
        }
        f.display().to_string()
    }

    /// What `cam_job_files` answers: these posts (as `kind, path-or-name`) and one machine.
    fn job_reads(&self, posts: &[(&str, &str)], machine: bool) {
        let posts: Vec<Value> = posts
            .iter()
            .enumerate()
            .map(|(i, (kind, what))| {
                let setup = if i == 0 { Value::Null } else { json!(format!("S{i}")) };
                match *kind {
                    "file" => json!({"setup": setup, "kind": "file", "path": what}),
                    "named" => json!({"setup": setup, "kind": "named", "name": what}),
                    _ => json!({"setup": setup, "kind": "builtin"}),
                }
            })
            .collect();
        *self.files.lock().unwrap() =
            json!({"format": 78, "posts": posts, "machines": [{"setup": null, "label": machine_label(), "embedded": machine}], "problems": []});
    }
}

/// A shop with a template and a post in the PDM, and a piece; this PC has them all.
fn shop(bed: &Bed) -> Workspace<'_> {
    let mut ws = Workspace::open(bed.root.path(), &bed.server, me()).unwrap();
    for (path, bytes) in [("Shop/Router.camproj", &b"template v1"[..]), ("Shop/Router.cps", b"post v1"), ("Project A/Plate.sc", b"plate v1")] {
        let file = bed.local(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        ws.add(&p(path)).unwrap();
    }
    ws
}

/// Someone else checks in a new version of a shop file (the server only; this PC keeps the old).
fn new_version_elsewhere(server: &Flaky, path: &str, bytes: &[u8]) {
    let item = server.find(&p(path)).unwrap().unwrap();
    server.check_out(&item.id, &lead()).unwrap();
    server.check_in(&item.id, &item.current.id, bytes, &lead(), &[], false).unwrap();
}

fn post_file(bed: &Bed) -> String {
    bed.local("Shop/Router.cps").display().to_string()
}

#[test]
fn a_job_is_built_and_posted_from_current_shop_files_and_recorded() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let records = CamRecords::load(bed.root.path()).unwrap();
    let job = records.of_piece(&p("Project A/Plate.sc"))[0].clone();
    assert_eq!(job.template.as_ref().unwrap().to_string(), "Shop/Router.camproj v1");
    assert_eq!(job.posts.iter().map(ToString::to_string).collect::<Vec<_>>(), ["Shop/Router.cps v1"]);

    let out = bed.root.path().join("Plate.sbp");
    let done = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap();
    assert!(out.is_file());
    let check = done.shop.unwrap();
    assert!(check.warnings.is_empty());
    assert_eq!(check.machines, [machine_label()]);
    let posted = &CamRecords::load(bed.root.path()).unwrap().posted[0];
    assert!(posted.shop_checked && posted.number == Some(1) && posted.out == out.display().to_string());
    assert_eq!(posted.posts.iter().map(ToString::to_string).collect::<Vec<_>>(), ["Shop/Router.cps v1"]);
    assert!(shop_news(&ws, &job).is_empty());
    assert!(push.job.is_file());
}

#[test]
fn a_swapped_edited_or_outdated_post_is_refused_and_writes_nothing() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = bed.root.path().join("Plate.sbp");

    // Another post slid in over the shop's (its read-only attribute cleared first).
    let post = bed.local("Shop/Router.cps");
    set_read_only(&post, false).unwrap();
    std::fs::write(&post, b"someone else's post").unwrap();
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap_err();
    assert!(matches!(&e, CamError::Shop(_)) && e.to_string().contains("Shop/Router.cps isn't its checked-in version 1"), "{e}");
    assert!(!out.exists(), "nothing was posted");

    // Put back; then a newer version is checked in elsewhere: this PC's v1 is refused until it gets v2.
    std::fs::write(&post, b"post v1").unwrap();
    set_read_only(&post, true).unwrap();
    new_version_elsewhere(&bed.server, "Shop/Router.cps", b"post v2");
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap_err();
    assert!(e.to_string().contains("version 2 is on the server and this computer has 1"), "{e}");
    assert_eq!(shop_news(&ws, &job), ["post Shop/Router.cps is at version 2 (built with 1)"]);
    ws.get_latest(&p("Shop/Router.cps")).unwrap();
    let done = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap();
    assert_eq!(done.shop.unwrap().posts[0].number, 2);

    // Checked out and being edited: refused until it is checked in.
    ws.check_out(&p("Shop/Router.cps")).unwrap();
    std::fs::write(&post, b"post v3, not checked in").unwrap();
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap_err();
    assert!(e.to_string().contains("being edited"), "{e}");
}

#[test]
fn posts_from_outside_the_shop_and_jobs_with_no_machine_are_refused_together() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let shop_dir = p("Shop");
    bed.job_reads(&[("file", &post_file(&bed))], true);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = bed.root.path().join("Plate.sbp");

    let elsewhere = bed.root.path().parent().unwrap().join("Downloads").join("router.cps");
    std::fs::write(bed.local("Shop/Untracked.cps"), b"x").unwrap();
    std::fs::write(bed.local("Project A/Plate.sc").with_file_name("Local.cps"), b"x").unwrap();
    let in_project = bed.local("Project A/Local.cps").display().to_string();
    let untracked = bed.local("Shop/Untracked.cps").display().to_string();
    bed.job_reads(
        &[
            ("file", &post_file(&bed)),
            ("named", "Haas"),
            ("builtin", ""),
            ("file", &elsewhere.display().to_string()),
            ("file", "router.cps"),
            ("file", &in_project),
            ("file", &untracked),
        ],
        false,
    );
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap_err();
    let CamError::Shop(problems) = &e else { panic!("{e}") };
    let all = problems.join("\n");
    for want in [
        "setup S1 uses the CAM program's own post `Haas`",
        "setup S2 has no post chosen",
        "isn't under the local root",
        "router.cps is a relative path",
        "Project A/Local.cps isn't in the shop folder Shop",
        "Shop/Untracked.cps isn't in the PDM",
        "the job has no machine",
    ] {
        assert!(all.contains(want), "missing {want:?} in:\n{all}");
    }
    assert_eq!(problems.len(), 7, "{all}");
    assert!(!out.exists());
}

#[test]
fn an_answer_that_names_no_post_or_no_machine_isnt_clean() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let shop_dir = p("Shop");
    for (answer, want) in [
        (json!({"format": 78, "posts": [], "machines": [{"setup": null, "label": "m", "embedded": true}], "problems": []}), "which posts"),
        (json!({"machines": [{"setup": null, "label": "m", "embedded": true}]}), "which posts"),
        (json!({"posts": [{"setup": null, "kind": "file", "path": post_file(&bed)}], "machines": []}), "which machine"),
        (json!({"posts": [{"setup": null, "kind": "file", "path": post_file(&bed)}]}), "which machine"),
    ] {
        let e = pdm_agent_core::cam::check_job_shop(&ws, &shop_dir, &answer).unwrap_err();
        assert!(e.to_string().contains(want), "{answer}: {e}");
    }
}

#[test]
fn a_post_changed_while_posting_spoils_the_program() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let shop_dir = p("Shop");
    bed.job_reads(&[("file", &post_file(&bed))], true);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = bed.root.path().join("Plate.sbp");
    *bed.during_post.lock().unwrap() = Some((bed.local("Shop/Router.cps"), b"changed mid-post".to_vec()));
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap_err();
    assert!(e.to_string().contains("changed while the program was written"), "{e}");
    assert!(!out.exists() && bed.root.path().join("Plate.sbp.not-verified").is_file());
    assert!(CamRecords::load(bed.root.path()).unwrap().posted.is_empty(), "a spoiled program isn't recorded as posted");
}

#[test]
fn an_unreachable_server_is_a_warning_and_no_shop_dir_checks_nothing() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let shop_dir = p("Shop");
    bed.job_reads(&[("file", &post_file(&bed))], true);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = bed.root.path().join("Plate.sbp");

    bed.server.down.store(true, Ordering::SeqCst);
    let done = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap();
    let warnings = done.shop.unwrap().warnings;
    assert!(warnings.len() == 1 && warnings[0].contains("couldn't confirm Shop/Router.cps v1 is the newest"), "{warnings:?}");
    // A changed post is refused even then.
    let post = bed.local("Shop/Router.cps");
    set_read_only(&post, false).unwrap();
    std::fs::write(&post, b"swapped while the server is away").unwrap();
    assert!(post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).is_err());

    // Without shop_dir nothing about shop files is checked, and the record says so.
    let done = post_job(&ws, &mut reg, None, &job.job, &out, None, None).unwrap();
    assert!(done.shop.is_none());
    let posted = CamRecords::load(bed.root.path()).unwrap().posted;
    assert_eq!(posted.len(), 2);
    assert!(posted[0].shop_checked && !posted[0].warnings.is_empty());
    assert!(!posted[1].shop_checked && posted[1].posts.is_empty());
}

#[test]
fn a_template_outside_the_shop_or_a_connector_that_cant_say_is_refused_and_leaves_nothing() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let shop_dir = p("Shop");
    bed.job_reads(&[("file", &post_file(&bed))], true);
    std::fs::write(bed.local("Project A/Old.camproj"), b"a template kept in a project").unwrap();

    let mut reg = bed.registry("Project A/Old.camproj", true);
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap_err();
    assert!(e.to_string().contains("the template Project A/Old.camproj isn't in the shop folder Shop"), "{e}");
    assert!(!bed.local("CAM/Project A/Plate/Plate.camproj").exists(), "the job built for nothing was removed");
    assert!(!bed.local("CAM/Project A/Plate/model/Plate.sc").exists(), "and its pinned copy");
    assert!(!bed.local("CAM/Project A/Plate").exists(), "and the folders made for them");
    assert!(CamRecords::load(bed.root.path()).unwrap().jobs.is_empty());

    let mut reg = bed.registry("Shop/Router.camproj", false);
    let e = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap_err();
    assert!(e.to_string().contains("can't say which posts the job reads"), "{e}");
    // Without shop_dir the same connector builds as before.
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, None).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    assert!(job.template.is_none() && job.posts.is_empty());
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &bed.root.path().join("x.sbp"), None, None).unwrap_err();
    assert!(e.to_string().contains("can't say which posts"), "{e}");
}

#[test]
fn records_written_before_shop_pins_still_load_and_newer_ones_are_refused() {
    let bed = Bed::new();
    let dir = bed.root.path().join(".pdm-agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("cam.json"),
        r#"{"format": 1, "jobs": {"cam/a/plate/plate.camproj": {"job": "CAM/A/Plate/Plate.camproj", "piece": "A/Plate.sc", "item": "i1",
            "version": "v1", "number": 1, "model": "CAM/A/Plate/model/Plate.sc", "model_sha256": "x", "connector": "cam", "built": null, "at": 0}}}"#,
    )
    .unwrap();
    let r = CamRecords::load(bed.root.path()).unwrap();
    let job = r.jobs.values().next().unwrap();
    assert!(job.template.is_none() && job.posts.is_empty() && r.posted.is_empty() && r.outbox.is_empty() && r.pulled.is_empty() && r.sheets.is_empty() && job.machines.is_empty());
    r.save(bed.root.path()).unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.join("cam.json")).unwrap()).unwrap();
    assert_eq!(saved["format"], 7);
    std::fs::write(dir.join("cam.json"), r#"{"format": 8, "jobs": {}}"#).unwrap();
    assert!(CamRecords::load(bed.root.path()).is_err());
}

/// What a user allowed is what is used: a valid newer post that arrived after the prompt is
/// refused too, until it is allowed.
#[test]
fn a_post_other_than_the_one_allowed_is_refused_even_when_current() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let shop_dir = p("Shop");
    bed.job_reads(&[("file", &post_file(&bed))], true);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let allowed = pdm_agent_core::cam::check_job(&ws, &mut reg, &shop_dir, &job.job, None).unwrap().posts;
    assert_eq!(allowed[0].number, 1);

    // Between the prompt and the post, v2 is checked in elsewhere and this PC gets it.
    new_version_elsewhere(&bed.server, "Shop/Router.cps", b"post v2");
    ws.get_latest(&p("Shop/Router.cps")).unwrap();
    let out = bed.root.path().join("Plate.sbp");
    let e = post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, Some(&allowed)).unwrap_err();
    assert!(e.to_string().contains("changed after they were allowed: allowed Shop/Router.cps v1, now Shop/Router.cps v2"), "{e}");
    assert!(!out.exists());
}


/// Each job built, program posted and job re-pinned reaches the server as a record, the program
/// with its exact bytes; nothing waits afterwards and the program copies are gone.
#[test]
fn records_reach_the_server_with_the_program_as_posted() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = job.job.to_local(bed.root.path()).with_file_name("Plate.sbp");
    post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap();
    let v1 = bed.server.find(&p("Project A/Plate.sc")).unwrap().unwrap().current;
    ws.check_out(&p("Project A/Plate.sc")).unwrap();
    std::fs::write(bed.local("Project A/Plate.sc"), b"plate v2").unwrap();
    ws.check_in(&p("Project A/Plate.sc"), &mut Registry::new(Vec::new()), &mut |_, _| true, false).unwrap();
    refresh_pinned(&ws, &mut reg, &p("Project A/Plate.sc")).unwrap();
    assert_eq!(CamRecords::load(bed.root.path()).unwrap().waiting(), 3);

    let sent = send_cam_records(&ws).unwrap();
    assert_eq!((sent.sent, sent.waiting, sent.refused.len()), (3, 0, 0), "{sent:?}");
    let kept = bed.server.inner.cam_records();
    let v2 = bed.server.find(&p("Project A/Plate.sc")).unwrap().unwrap().current;
    assert!(matches!(&kept[0].event, CamEvent::Built { template: Some(t) } if t.number == 1), "{:?}", kept[0].event);
    assert_eq!(kept[0].piece.as_ref().unwrap().version, v1.id);
    assert_eq!(kept[0].posts.iter().map(|f| f.number).collect::<Vec<_>>(), [1]);
    // The label CamCraft gives is a full path outside the root: only its file name goes.
    assert_eq!((kept[0].machines.clone(), kept[0].workstation.as_str(), kept[0].shop_checked), (vec!["router.mch".to_string()], "PC3", true));
    assert_eq!(kept[1].machines, ["router.mch"]);
    match &kept[1].event {
        CamEvent::Posted { program, size, .. } => assert_eq!((program.as_str(), *size), ("CAM/Project A/Plate/Plate.sbp", 8)),
        other => panic!("{other:?}"),
    }
    assert_eq!(bed.server.inner.cam_program_bytes(&kept[1].id).unwrap(), b"G0 X0 Y0");
    assert!(matches!(&kept[2].event, CamEvent::Refreshed { .. }));
    assert_eq!(kept[2].piece.as_ref().unwrap().version, v2.id);
    let copies = bed.root.path().join(".pdm-agent").join("cam-outbox");
    assert_eq!(std::fs::read_dir(&copies).map(|d| d.count()).unwrap_or(0), 0, "no program copy left");
    assert_eq!(send_cam_records(&ws).unwrap(), CamSend::default(), "nothing more to send");
}

/// Building and posting don't wait for the server: the records wait, with an exact copy of the
/// program (not the file, which may change), and go once when it answers; a resend of the same
/// record id is the same record.
#[test]
fn records_wait_while_the_server_is_down_and_go_once_later() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    bed.server.records_down.store(true, Ordering::SeqCst);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    let out = bed.root.path().join("elsewhere").join("Plate.sbp");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &out, None, None).unwrap();

    let s = send_cam_records(&ws).unwrap();
    assert_eq!((s.sent, s.waiting), (0, 2));
    assert!(s.why.as_deref().unwrap_or_default().contains("can't be reached"), "{s:?}");
    assert!(s.summary().unwrap().contains("2 CAM record(s) wait for the server"));
    std::fs::write(&out, b"edited after posting").unwrap();

    bed.server.records_down.store(false, Ordering::SeqCst);
    let s = send_cam_records(&ws).unwrap();
    assert_eq!((s.sent, s.waiting), (2, 0), "{s:?}");
    let kept = bed.server.inner.cam_records();
    assert_eq!(bed.server.inner.cam_program_bytes(&kept[1].id).unwrap(), b"G0 X0 Y0", "the copy made at posting, not the file now");
    assert!(matches!(&kept[1].event, CamEvent::Posted { program, .. } if program == "elsewhere/Plate.sbp"));
    assert!(bed.server.inner.record_cam(&kept[0], None).unwrap(), "the same record again is a duplicate");
    assert_eq!(bed.server.inner.cam_records().len(), 2);
}

/// A record the server refuses (here: a piece hash that isn't the version's) is kept, marked
/// with the reason, shown, and never sent again; the others still go.
#[test]
fn a_record_the_server_refuses_is_kept_marked_and_not_sent_again() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    bed.server.records_down.store(true, Ordering::SeqCst);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &bed.root.path().join("Plate.sbp"), None, None).unwrap();
    let mut records = CamRecords::load(bed.root.path()).unwrap();
    records.outbox[0].record.piece.as_mut().unwrap().sha256 = "0".repeat(64);
    records.save(bed.root.path()).unwrap();

    bed.server.records_down.store(false, Ordering::SeqCst);
    let s = send_cam_records(&ws).unwrap();
    assert_eq!((s.sent, s.waiting, s.refused.len()), (1, 0, 1), "{s:?}");
    assert!(s.refused[0].1.contains("content check failed"), "{s:?}");
    let records = CamRecords::load(bed.root.path()).unwrap();
    assert_eq!(records.outbox.len(), 1);
    assert!(records.outbox[0].refused.is_some());
    assert_eq!(send_cam_records(&ws).unwrap(), CamSend::default(), "a refused record isn't sent again");
    assert_eq!(bed.server.inner.cam_records().len(), 1, "only the program's record arrived");
}

/// A record the server has no route for (an older server) stays unmarked and waits; the next
/// record still goes. A not-found answer is a refusal.
#[test]
fn a_record_with_no_route_waits_and_the_next_still_goes() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    bed.server.records_down.store(true, Ordering::SeqCst);
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    post_job(&ws, &mut reg, Some(&shop_dir), &job.job, &bed.root.path().join("Plate.sbp"), None, None).unwrap();
    bed.server.records_down.store(false, Ordering::SeqCst);

    bed.server.built_refusal.store(1, Ordering::SeqCst);
    let s = send_cam_records(&ws).unwrap();
    assert_eq!((s.sent, s.waiting, s.refused.len()), (1, 1, 0), "{s:?}");
    assert!(s.why.as_deref().unwrap_or_default().contains("has no route"), "{s:?}");
    let records = CamRecords::load(bed.root.path()).unwrap();
    assert_eq!(records.outbox.len(), 1);
    assert!(records.outbox[0].refused.is_none(), "kept unmarked");
    assert!(matches!(records.outbox[0].record.event, CamEvent::Built { .. }));

    bed.server.built_refusal.store(2, Ordering::SeqCst);
    let s = send_cam_records(&ws).unwrap();
    assert_eq!((s.sent, s.waiting, s.refused.len()), (0, 0, 1), "{s:?}");
    assert!(CamRecords::load(bed.root.path()).unwrap().outbox[0].refused.is_some());
}

#[test]
fn a_sheet_job_is_recorded_with_its_sheet_and_refused_once_the_sheet_is_replaced() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let sheet_file = bed.local("Project A/Nests/Sheet 1.dxf");
    std::fs::create_dir_all(sheet_file.parent().unwrap()).unwrap();
    std::fs::write(&sheet_file, b"0\nSECTION\n").unwrap();
    ws.add(&p("Project A/Nests/Sheet 1.dxf")).unwrap();
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    let job = p("CAM/Sheets/Sheet 1/Sheet 1.camproj");
    let plan = json!({"sheet": {"length": 2438.4, "width": 1219.2, "thickness": 19}, "operations": []});

    // Never outside the CAM jobs folder.
    let outside = push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &p("Project A/Sheet 1.camproj"), plan.clone(), Some(&shop_dir));
    assert!(outside.unwrap_err().to_string().contains("CAM jobs folder"));

    let push = push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &job, plan.clone(), Some(&shop_dir)).unwrap();
    assert!(push.job.is_file());
    assert_eq!(push.sheet_number, Some(1), "the sheet is checked in, so its version is recorded");
    let records = CamRecords::load(bed.root.path()).unwrap();
    let sj = &records.sheets[&job.key()];
    assert_eq!(sj.sheet.as_str(), "Project A/Nests/Sheet 1.dxf");
    assert_eq!(sj.template.as_ref().unwrap().to_string(), "Shop/Router.camproj v1");
    assert_eq!(sj.built["operations"][1]["hold"], "vacuum");
    let built = records.outbox.last().unwrap();
    assert!(matches!(built.record.event, CamEvent::Built { .. }));
    assert_eq!(built.record.piece.as_ref().unwrap().sha256, sj.sheet_sha256);

    // Never over a job that is there.
    assert!(matches!(
        push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &job, plan, Some(&shop_dir)),
        Err(CamError::JobExists(_))
    ));

    // Posted while the sheet is the one it was built from; the program record names the sheet.
    let out = bed.root.path().join("Sheet 1.sbp");
    post_job(&ws, &mut reg, Some(&shop_dir), &job, &out, None, None).unwrap();
    let posted = CamRecords::load(bed.root.path()).unwrap().outbox.last().unwrap().record.clone();
    assert!(matches!(posted.event, CamEvent::Posted { .. }));
    assert_eq!(posted.piece.unwrap().sha256, sj.sheet_sha256);

    // A different sheet slid in under the same name: no program.
    set_read_only(&sheet_file, false).unwrap();
    std::fs::write(&sheet_file, b"another nest").unwrap();
    let out2 = bed.root.path().join("Sheet 1b.sbp");
    match post_job(&ws, &mut reg, Some(&shop_dir), &job, &out2, None, None) {
        Err(CamError::SheetReplaced { sheet }) => assert_eq!(sheet.as_str(), "Project A/Nests/Sheet 1.dxf"),
        other => panic!("{other:?}"),
    }
    assert!(!out2.exists());
}

/// A router build skips the stages the plan has no contours for, records only the programs it
/// built, and checks the setup sheet in beside the sheet DXF. If the setup sheet can't be written,
/// the jobs are taken back and the build can be run again.
#[test]
fn a_router_build_skips_empty_stages_and_checks_the_setup_sheet_in() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let sheet_file = bed.local("Project A/Nests/Sheet 1.dxf");
    std::fs::create_dir_all(sheet_file.parent().unwrap()).unwrap();
    std::fs::write(&sheet_file, b"0\nSECTION\n").unwrap();
    ws.add(&p("Project A/Nests/Sheet 1.dxf")).unwrap();
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");
    let job = p("CAM/Sheets/Sheet 1/Sheet 1.camproj");
    // Plain parts: mounting holes and outside cuts, no inside features.
    let plan = json!({"mode": "router_3_stage", "sheet": {"length": 2438.4, "width": 1219.2, "thickness": 19}, "operations": [
        {"kind": "mount_holes", "tool": "t", "chains": ["m1"]},
        {"kind": "cut_out", "tool": "t", "chains": ["o1"]},
    ]});

    // The setup sheet's name is taken by someone's file: the build is refused, and its jobs are
    // taken back, so it can be run again once the file is moved.
    let setup = bed.local("Project A/Nests/Sheet 1-setup.md");
    std::fs::write(&setup, b"someone's setup sheet").unwrap();
    let err = push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &job, plan.clone(), Some(&shop_dir)).unwrap_err().to_string();
    assert!(err.contains("Sheet 1-setup.md"), "{err}");
    assert!(!bed.local("CAM/Sheets/Sheet 1/Sheet 1-1-mount.camproj").exists(), "the refused build's jobs are taken back");
    assert!(CamRecords::load(bed.root.path()).unwrap().sheets.is_empty(), "no job is recorded");
    std::fs::remove_file(&setup).unwrap();

    let push = push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &job, plan, Some(&shop_dir)).unwrap();
    let records = CamRecords::load(bed.root.path()).unwrap();
    let keys: Vec<&String> = records.sheets.keys().collect();
    assert_eq!(records.sheets.len(), 2, "only the two programs the plan uses are recorded: {keys:?}");
    assert!(records.sheets.contains_key(&p("CAM/Sheets/Sheet 1/Sheet 1-1-mount.camproj").key()));
    assert!(records.sheets.contains_key(&p("CAM/Sheets/Sheet 1/Sheet 1-3-outside.camproj").key()));
    assert!(!bed.local("CAM/Sheets/Sheet 1/Sheet 1-2-inside.camproj").exists(), "the empty stage has no job file");
    let setup_file = push.setup_sheet_file.unwrap_or_else(|| panic!("the router build has no setup sheet: {:?}", push.result));
    assert_eq!(setup_file["name"], json!("Sheet 1-setup.md"));
    assert!(setup_file["version_id"].as_str().is_some_and(|id| !id.is_empty()), "{setup_file}");
    assert!(setup.is_file(), "the setup sheet is beside the sheet DXF");
    assert!(ws.server().find(&p("Project A/Nests/Sheet 1-setup.md")).unwrap().is_some(), "and checked in");
    let programs = push.result["programs"].as_array().unwrap();
    assert_eq!(programs.len(), 2);
    assert_eq!(programs[0]["stage"], json!(1));
    assert_eq!(programs[1]["stage"], json!(2), "the programs renumber: the outside program runs second");

    // The build checked its post against the shop folder: posting without it says the post can't
    // be checked, not that it changed.
    let out = bed.root.path().join("Sheet 1-1-mount.nc");
    let e = post_job(&ws, &mut reg, None, &p("CAM/Sheets/Sheet 1/Sheet 1-1-mount.camproj"), &out, None, None).unwrap_err().to_string();
    assert!(e.contains("shop folder"), "{e}");
    assert!(!out.exists(), "nothing is posted");
}

/// A built job, as `a_job_is_built_and_posted...` builds it, ready to post: `(job, out)`.
fn built_job(bed: &Bed, ws: &Workspace, reg: &mut Registry) -> (ProjectPath, PathBuf) {
    bed.job_reads(&[("file", &post_file(bed))], true);
    push_to_cam(ws, reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&p("Shop"))).unwrap();
    let job = CamRecords::load(bed.root.path()).unwrap().of_piece(&p("Project A/Plate.sc"))[0].clone();
    (job.job, bed.root.path().join("Plate.sbp"))
}

#[test]
fn a_job_built_on_another_computer_posts_with_this_computers_copy_of_its_shop_post() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let (job, out) = built_job(&bed, &ws, &mut reg);
    let shop_dir = p("Shop");

    // Built here: the job names this computer's post, so the post names none.
    post_job(&ws, &mut reg, Some(&shop_dir), &job, &out, None, None).unwrap();
    assert!(bed.last(Operation::CamPost).unwrap().get("cps").is_none(), "no post is named for a job that names this computer's post");

    // Built on another computer: the job names that computer's Shop/Router.cps.
    let foreign = bed.elsewhere("Shop/Router.cps");
    bed.job_reads(&[("file", &foreign)], true);
    let done = post_job(&ws, &mut reg, Some(&shop_dir), &job, &out, None, None).unwrap();
    let check = done.shop.unwrap();
    assert_eq!(check.posts.iter().map(ToString::to_string).collect::<Vec<_>>(), ["Shop/Router.cps v1"]);
    assert_eq!(check.repointed.len(), 1, "{:?}", check.repointed);
    assert_eq!(check.repointed[0].from, foreign);
    assert_eq!(check.repointed[0].to.as_str(), "Shop/Router.cps");
    assert_eq!(bed.last(Operation::CamPost).unwrap()["cps"], post_file(&bed), "posted with this computer's copy, for this run only");
    let posted = CamRecords::load(bed.root.path()).unwrap().posted.last().unwrap().clone();
    assert_eq!(posted.posts.iter().map(ToString::to_string).collect::<Vec<_>>(), ["Shop/Router.cps v1"]);
    assert!(
        posted.warnings.iter().any(|w| w == "the job names another computer's file Router.cps, so it was posted with this computer's copy Shop/Router.cps v1"),
        "{:?}",
        posted.warnings
    );
    for w in &posted.warnings {
        assert!(!w.contains(&foreign) && !w.contains(&bed.root.path().display().to_string()) && !w.contains("OtherPC"), "{w}");
    }
}

#[test]
fn another_computers_shop_post_with_no_copy_here_is_refused_naming_both() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let (job, out) = built_job(&bed, &ws, &mut reg);
    let foreign = bed.elsewhere("Shop/Other.cps");
    bed.job_reads(&[("file", &foreign)], true);
    let e = post_job(&ws, &mut reg, Some(&p("Shop")), &job, &out, None, None).unwrap_err();
    assert!(matches!(&e, CamError::Shop(_)), "{e}");
    let text = e.to_string();
    assert!(text.contains(&foreign) && text.contains("Shop/Other.cps isn't in the PDM"), "{text}");
    assert!(!out.exists());
}

#[test]
fn another_computers_shop_post_is_refused_when_this_computers_copy_is_changed() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let (job, out) = built_job(&bed, &ws, &mut reg);
    let post = bed.local("Shop/Router.cps");
    set_read_only(&post, false).unwrap();
    std::fs::write(&post, b"someone else's post").unwrap();
    let foreign = bed.elsewhere("Shop/Router.cps");
    bed.job_reads(&[("file", &foreign)], true);
    let text = post_job(&ws, &mut reg, Some(&p("Shop")), &job, &out, None, None).unwrap_err().to_string();
    assert!(text.contains(&foreign) && text.contains("Shop/Router.cps isn't its checked-in version 1"), "{text}");
    assert!(!out.exists());
}

#[test]
fn a_post_in_another_computers_other_folder_stays_refused() {
    let bed = Bed::new();
    let ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let (job, out) = built_job(&bed, &ws, &mut reg);
    bed.job_reads(&[("file", &bed.elsewhere("Tools/Router.cps"))], true);
    let text = post_job(&ws, &mut reg, Some(&p("Shop")), &job, &out, None, None).unwrap_err().to_string();
    assert!(text.contains("isn't under the local root"), "{text}");
    assert!(!out.exists());
}

#[test]
fn a_job_with_two_posts_one_of_them_another_computers_is_refused() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let second = bed.local("Shop/Second.cps");
    std::fs::write(&second, b"second post v1").unwrap();
    ws.add(&p("Shop/Second.cps")).unwrap();
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let (job, out) = built_job(&bed, &ws, &mut reg);
    bed.job_reads(&[("file", &bed.elsewhere("Shop/Router.cps")), ("file", &second.display().to_string())], true);
    let text = post_job(&ws, &mut reg, Some(&p("Shop")), &job, &out, None, None).unwrap_err().to_string();
    assert!(text.contains("more than one post"), "{text}");
    assert!(!out.exists());
}

#[test]
fn builds_tell_the_cam_program_this_computers_shop_folder() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    let want = json!({"folder": bed.local("Shop").display().to_string(), "dir": "Shop", "root": bed.root.path().display().to_string()});
    built_job(&bed, &ws, &mut reg);
    assert_eq!(bed.last(Operation::CamBuildJob).unwrap()["shop"], want);

    let sheet_file = bed.local("Project A/Nests/Sheet 1.dxf");
    std::fs::create_dir_all(sheet_file.parent().unwrap()).unwrap();
    std::fs::write(&sheet_file, b"0\nSECTION\n").unwrap();
    ws.add(&p("Project A/Nests/Sheet 1.dxf")).unwrap();
    let plan = json!({"sheet": {"length": 2438.4, "width": 1219.2, "thickness": 19}, "operations": []});
    push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &p("CAM/Sheets/Sheet 1/Sheet 1.camproj"), plan, Some(&p("Shop"))).unwrap();
    let args = bed.last(Operation::CamBuildSheetJob).unwrap();
    assert_eq!(args["shop"], want, "beside the plan, not in it");
    assert!(args["plan"].get("shop").is_none());

    // With no shop folder configured, nothing is re-pointed.
    push_to_cam(&ws, &mut reg, &p("CAM2"), &p("Project A/Plate.sc"), None, None).unwrap();
    assert!(bed.last(Operation::CamBuildJob).unwrap().get("shop").is_none());
}

/// The shop's machine file, in the PDM, and the build's answer that it pointed the template's
/// machine (another computer's) at it. The path the template named.
fn machine_pointed_here(bed: &Bed, ws: &mut Workspace, file: &str, in_pdm: bool) -> String {
    let mch = bed.local(file);
    std::fs::write(&mch, b"machine v1").unwrap();
    if in_pdm {
        ws.add(&p(file)).unwrap();
    }
    let from = bed.elsewhere(file);
    *bed.repointed.lock().unwrap() = json!([{"what": "the machine", "from": from, "to": mch.display().to_string()}]);
    from
}

#[test]
fn a_build_points_the_machine_only_at_this_computers_current_copy() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    std::fs::write(bed.local("Project A/Bracket.sc"), b"bracket v1").unwrap();
    ws.add(&p("Project A/Bracket.sc")).unwrap();
    let from = machine_pointed_here(&bed, &mut ws, "Shop/Router.mch", true);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let shop_dir = p("Shop");

    // This computer's copy is current: built, and the record says what was re-pointed.
    push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Plate.sc"), None, Some(&shop_dir)).unwrap();
    let built = CamRecords::load(bed.root.path()).unwrap().outbox.last().unwrap().record.clone();
    assert!(
        built.warnings.iter().any(|w| w == "the template names another computer's file Router.mch as the machine, so the job uses this computer's copy Shop/Router.mch"),
        "{:?}",
        built.warnings
    );
    for w in &built.warnings {
        assert!(!w.contains(&from) && !w.contains("OtherPC") && !w.contains(&bed.root.path().display().to_string()), "{w}");
    }

    // Changed here: refused, and the new job is taken away.
    let mch = bed.local("Shop/Router.mch");
    set_read_only(&mch, false).unwrap();
    std::fs::write(&mch, b"someone else's machine").unwrap();
    let text = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Bracket.sc"), None, Some(&shop_dir)).unwrap_err().to_string();
    assert!(text.contains(&from) && text.contains("Shop/Router.mch isn't its checked-in version 1"), "{text}");
    assert!(!bed.local("CAM/Project A/Bracket/Bracket.camproj").exists(), "the refused job is taken away");
}

#[test]
fn a_sheet_build_that_points_the_machine_at_a_file_not_in_the_pdm_is_refused() {
    let bed = Bed::new();
    let mut ws = shop(&bed);
    let sheet_file = bed.local("Project A/Nests/Sheet 1.dxf");
    std::fs::create_dir_all(sheet_file.parent().unwrap()).unwrap();
    std::fs::write(&sheet_file, b"0\nSECTION\n").unwrap();
    ws.add(&p("Project A/Nests/Sheet 1.dxf")).unwrap();
    let from = machine_pointed_here(&bed, &mut ws, "Shop/Other.mch", false);
    let mut reg = bed.registry("Shop/Router.camproj", true);
    bed.job_reads(&[("file", &post_file(&bed))], true);
    let job = p("CAM/Sheets/Sheet 1/Sheet 1.camproj");
    let plan = json!({"sheet": {"length": 2438.4, "width": 1219.2, "thickness": 19}, "operations": []});
    let text = push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &job, plan, Some(&p("Shop"))).unwrap_err().to_string();
    assert!(text.contains(&from) && text.contains("Shop/Other.mch isn't in the PDM"), "{text}");
    assert!(!job.to_local(bed.root.path()).exists(), "the refused job is taken away");
}
