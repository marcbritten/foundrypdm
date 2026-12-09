//! The STEP copy for CamCraft, against the CamCraft and SolidCraft installed on this computer
//! (2026-12-09). A CamCraft program that refuses a `.sc` design at "import model" gets a STEP copy
//! that the SolidCraft connector exports with `solidcraft-cli`. The job links the STEP copy, and the
//! posted program is checked against it.
//!
//! A `.sc` job whose new version CamCraft refuses becomes a STEP job when the job is refreshed. A STEP
//! job gets a new STEP copy when its design is checked in again.
//!
//! Skipped unless `PDM_LIVE_CAMCRAFT` is set, `PDM_LIVE_SOLIDCRAFT` is `1`, a `camcraft-cli` answers
//! and `PDM_TEST_CAM_TEMPLATE` names a CamCraft job template. Each test also needs its own design
//! variable: `PDM_TEST_SC_DESIGN`, `PDM_TEST_SC_DESIGN_WIDE` or `PDM_TEST_SC_INCH_DESIGN`.
//! `PDM_SOLIDCRAFT_CLI` names the `solidcraft-cli` to run (default: on the PATH). The build steps and
//! the tool are test values, not shop data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamRecords, job_paths, post_job, push_to_cam, refresh_jobs};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::Connector;
use pdm_agent_core::hash::{sha256_bytes, sha256_file};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_camcraft::cli::CamCraftPrograms;
use pdm_agent_camcraft::connector::CamCraftConnector;
use pdm_agent_solidcraft::connector::SolidCraftConnector;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod common;

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The CamCraft job template that `PDM_TEST_CAM_TEMPLATE` names, when it names a file.
fn template() -> Option<PathBuf> {
    let t = PathBuf::from(std::env::var_os("PDM_TEST_CAM_TEMPLATE")?);
    t.is_file().then_some(t)
}

/// The template when every live condition holds, else None with the reason printed.
fn live() -> Option<PathBuf> {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return None;
    }
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run against the installed SolidCraft");
        return None;
    }
    if CamCraftPrograms::locate(common::cli_path().as_deref(), None).version().is_err() {
        eprintln!("skipped: no camcraft-cli here");
        return None;
    }
    let Some(template) = template() else {
        eprintln!("skipped: set PDM_TEST_CAM_TEMPLATE to a CamCraft job template with a setup and the tool `T1 3/8 Flat`");
        return None;
    };
    Some(template)
}

/// The `solidcraft-cli` to run: `PDM_SOLIDCRAFT_CLI`, else the one on the PATH.
fn sc_cli() -> PathBuf {
    std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"))
}

/// The file that the variable `var` names, when it names a file. Else it prints the skip line, with
/// `what` as the sample's description, and returns None.
fn sample(var: &str, what: &str) -> Option<PathBuf> {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(p) if p.is_file() => Some(p),
        _ => {
            eprintln!("skipped: set {var} to {what}");
            None
        }
    }
}

/// The CamCraft connector and the SolidCraft connector, from one configuration.
fn registry(template: &Path, state: &Path) -> Registry {
    let config = AgentConfig::from_toml(&format!(
        r#"[[connector]]
id = "camcraft"
kind = "camcraft"
{cli}[connector.settings]
template = "{template}"
state_dir = "{state}"
build_steps = [
  {{ tool = "fit_stock", args = {{ margin = 2 }} }},
  {{ tool = "place_setup_origin", args = {{ source = "stock_box", point = "corner" }} }},
  {{ tool = "add_operation", args = {{ kind = "face", name = "Face1", tool = "T1 3/8 Flat" }} }},
  {{ tool = "edit_tool", args = {{ name = "T1 3/8 Flat", patch = {{ rpm = 18000 }} }} }},
]

[[connector]]
id = "solidcraft"
kind = "solidcraft"
cli = "{sc}"
"#,
        template = toml(template),
        state = toml(state),
        cli = common::cli_line(),
        sc = toml(&sc_cli()),
    ))
    .unwrap();
    let camcraft = CamCraftConnector::from_config(&config.connectors[0]);
    let solidcraft = SolidCraftConnector::from_config(&config.connectors[1]);
    let connectors: Vec<Box<dyn Connector>> = vec![Box::new(camcraft), Box::new(solidcraft)];
    Registry::new(connectors)
}

/// A temp root with `design` copied to `Project A/<name>`, and a server that holds nothing yet.
/// The test opens a workspace on it and adds the file.
fn bed(design: &Path, name: &str) -> (tempfile::TempDir, MemoryServer) {
    let root = tempfile::tempdir().unwrap();
    let file = ProjectPath::new(&format!("Project A/{name}")).unwrap().to_local(root.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::copy(design, &file).unwrap();
    (root, MemoryServer::new())
}

fn me() -> Holder {
    Holder { user: "pe".into(), host: "PC3".into() }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

/// The models CamCraft lists for the job, read with a job script.
fn models(job: &Path) -> Value {
    let scratch = tempfile::tempdir().unwrap();
    let js = format!("cam.load({});\ncam.call(\"get_job\", {{summary: true}}).models", serde_json::to_string(&toml(job)).unwrap());
    let run = CamCraftPrograms::locate(common::cli_path().as_deref(), None).script(&js, scratch.path(), Duration::from_secs(300)).unwrap();
    run.json().unwrap()
}

/// The entry of the job's models whose source is `file`, compared without case and with `/` only.
fn linked_model(job: &Path, file: &Path) -> Option<Value> {
    let want = file.display().to_string().replace('\\', "/").to_lowercase();
    models(job)
        .as_array()?
        .iter()
        .find(|m| m["source"]["path"].as_str().is_some_and(|path| path.replace('\\', "/").to_lowercase() == want))
        .cloned()
}

/// Save `source` as a format 81 design at `target`, with `solidcraft-cli`.
fn save_81(source: &Path, target: &Path) {
    let status = std::process::Command::new(sc_cli())
        .args(["run", "--in"])
        .arg(source)
        .arg("--save")
        .arg(target)
        .arg("--quiet")
        .status()
        .unwrap();
    assert!(status.success(), "solidcraft-cli run --save: {status}");
}

/// Check `bytes` in as the new version of `piece`, as a designer.
fn new_version(server: &MemoryServer, piece: &str, bytes: &[u8]) {
    let designer = Holder { user: "designer".into(), host: "PC1".into() };
    let item = server.find(&p(piece)).unwrap().unwrap();
    server.check_out(&item.id, &designer).unwrap();
    server.check_in(&item.id, &item.current.id, bytes, &designer, &[], false).unwrap();
}

#[test]
fn live_a_format_69_design_is_imported_as_sc() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_DESIGN", "a small single-body SolidCraft design in millimetres, in a format that CamCraft imports") else { return };
    let (root, server) = bed(&design, "Bracket.sc");
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p("Project A/Bracket.sc")).unwrap();
    let mut reg = registry(&template, &root.path().join("state"));

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Bracket.sc"), None, None).unwrap();
    assert!(push.step_copy.is_none(), "{:?}", push.step_copy);
    assert!(push.model.ends_with("Bracket.sc"), "{:?}", push.model);
    assert!(!p("CAM/Project A/Bracket/model/Bracket.step").to_local(root.path()).exists(), "no STEP copy was made");

    let (job, _) = job_paths(&p("CAM"), &p("Project A/Bracket.sc"), "camproj").unwrap();
    let outcome = post_job(&ws, &mut reg, None, &job, &root.path().join("Bracket.sbp"), None, None).unwrap();
    let program = std::fs::read(&outcome.out).unwrap();
    assert!(!program.is_empty(), "the program is empty");
    common::keep(&outcome.out, "step-bracket69.sbp");
}

#[test]
fn live_a_format_81_design_gets_a_step_copy_and_posts() {
    let Some(template) = live() else { return };
    let Some(source) = sample("PDM_TEST_SC_DESIGN", "a small single-body SolidCraft design in millimetres, in a format that CamCraft imports") else { return };
    // Save the bracket as format 81, which the CamCraft import refuses.
    let tmp = tempfile::tempdir().unwrap();
    let design = tmp.path().join("Bracket.sc");
    save_81(&source, &design);

    let (root, server) = bed(&design, "Bracket.sc");
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p("Project A/Bracket.sc")).unwrap();
    let design_digest = sha256_file(&p("Project A/Bracket.sc").to_local(root.path())).unwrap().0;
    let mut reg = registry(&template, &root.path().join("state"));

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Bracket.sc"), None, None).unwrap();
    let copy = push.step_copy.as_ref().expect("a STEP copy");
    assert!(copy.refused.contains("unsupported version"), "{}", copy.refused);
    assert!(push.model.ends_with("Bracket.step"), "{:?}", push.model);

    let records = CamRecords::load(root.path()).unwrap();
    let jobs = records.of_piece(&p("Project A/Bracket.sc"));
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let job_record = jobs[0];
    assert!(job_record.is_step(), "{job_record:?}");
    assert_eq!(job_record.model_sha256, sha256_file(&push.model).unwrap().0);
    assert_eq!(job_record.version_digest(), design_digest);

    // The CAM program's own check of its STEP copy passes when the program is posted.
    let (job, _) = job_paths(&p("CAM"), &p("Project A/Bracket.sc"), "camproj").unwrap();
    let outcome = post_job(&ws, &mut reg, None, &job, &root.path().join("Bracket.sbp"), None, None).unwrap();
    let program = std::fs::read(&outcome.out).unwrap();
    assert!(!program.is_empty(), "the program is empty");
    common::keep(&outcome.out, "step-bracket81.sbp");

    // The Built record sends the version digest and says the STEP copy was used.
    let records = CamRecords::load(root.path()).unwrap();
    let built = records
        .outbox
        .iter()
        .map(|o| &o.record)
        .find(|r| matches!(r.event, CamEvent::Built { .. }))
        .expect("the Built record");
    assert_eq!(built.piece.as_ref().unwrap().sha256, design_digest);
    assert!(built.warnings.iter().any(|w| w.contains("STEP copy")), "{:?}", built.warnings);
}

#[test]
fn live_an_inch_multi_body_design_gets_a_step_copy_at_its_size() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_INCH_DESIGN", "a multi-body SolidCraft design in inches") else { return };
    let (root, server) = bed(&design, "InchDesign.sc");
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p("Project A/InchDesign.sc")).unwrap();
    let mut reg = registry(&template, &root.path().join("state"));

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/InchDesign.sc"), None, None).unwrap();
    let copy = push.step_copy.as_ref().expect("the inch design gets a STEP copy");
    eprintln!("refused: {}", copy.refused);

    let list = models(&push.job);
    let step = push.model.display().to_string().replace('\\', "/").to_lowercase();
    let model = list
        .as_array()
        .and_then(|ms| ms.iter().find(|m| m["source"]["path"].as_str().is_some_and(|path| path.replace('\\', "/").to_lowercase() == step)))
        .unwrap_or_else(|| panic!("no model linked to the STEP copy: {list}"));
    eprintln!("bounds: {}", model["bounds"]);

    // The bounds in mm, each within 0.01.
    let close = |v: &Value, want: [f64; 3]| (0..3).all(|i| v[i].as_f64().is_some_and(|got| (got - want[i]).abs() <= 0.01));
    assert!(close(&model["bounds"]["min"], [0.0, 0.0, 19.05]), "min: {}", model["bounds"]["min"]);
    assert!(close(&model["bounds"]["max"], [1524.0, 609.6, 1016.0]), "max: {}", model["bounds"]["max"]);
}

#[test]
fn live_a_sc_job_whose_new_version_is_refused_becomes_a_step_job() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_DESIGN", "a small single-body SolidCraft design in millimetres, in a format that CamCraft imports") else { return };
    let (root, server) = bed(&design, "Bracket.sc");
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p("Project A/Bracket.sc")).unwrap();
    let mut reg = registry(&template, &root.path().join("state"));

    // Version 1 is format 69, which CamCraft imports as .sc.
    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Bracket.sc"), None, None).unwrap();
    assert!(push.step_copy.is_none(), "{:?}", push.step_copy);
    let (job, _) = job_paths(&p("CAM"), &p("Project A/Bracket.sc"), "camproj").unwrap();
    let job_file = job.to_local(root.path());
    let v1 = post_job(&ws, &mut reg, None, &job, &root.path().join("Bracket-v1.sbp"), None, None).unwrap();
    let v1_program = std::fs::read(&v1.out).unwrap();

    // Version 2 is the same design saved as format 81, which CamCraft refuses.
    let tmp = tempfile::tempdir().unwrap();
    let design81 = tmp.path().join("Bracket.sc");
    save_81(&design, &design81);
    let v2_bytes = std::fs::read(&design81).unwrap();
    let v2_digest = sha256_bytes(&v2_bytes);
    new_version(&server, "Project A/Bracket.sc", &v2_bytes);

    // The refresh turns the job into a STEP job.
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Bracket.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    let r = &done[0];
    assert!(r.pinned && r.reimported, "{r:?}");
    assert!(r.note.is_none(), "{:?}", r.note);
    let note = r.step_copy.as_ref().expect("a STEP copy note");
    assert!(note.contains("STEP copy"), "{note}");
    eprintln!("step_copy: {note}");

    let records = CamRecords::load(root.path()).unwrap();
    let jobs = records.of_piece(&p("Project A/Bracket.sc"));
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let rec = jobs[0];
    assert!(rec.is_step(), "{rec:?}");
    assert!(rec.model.as_str().ends_with("Bracket.step"), "{}", rec.model);
    let step_file = rec.model.to_local(root.path());
    let pinned_file = rec.pinned_copy().to_local(root.path());
    assert_eq!(rec.model_sha256, sha256_file(&step_file).unwrap().0);
    assert_eq!(rec.version_digest(), v2_digest);

    // The job links the STEP copy and no longer the pinned .sc.
    let linked = linked_model(&job_file, &step_file).expect("the job links the STEP copy");
    assert_eq!(linked["source"]["sha256"].as_str(), Some(rec.model_sha256.as_str()));
    assert!(linked_model(&job_file, &pinned_file).is_none(), "the job still links the pinned .sc");

    // The same design posts the same program.
    let v2 = post_job(&ws, &mut reg, None, &job, &root.path().join("Bracket-v2.sbp"), None, None).unwrap();
    let v2_program = std::fs::read(&v2.out).unwrap();
    assert!(!v2_program.is_empty(), "the program is empty");
    assert_eq!(v2_program, v1_program, "version 2 posts a different program");
    common::keep(&v2.out, "step-refresh-sc-to-step.sbp");

    // The Refreshed record carries the STEP note and the version 2 digest.
    let records = CamRecords::load(root.path()).unwrap();
    let refreshed = records
        .outbox
        .iter()
        .map(|o| &o.record)
        .rfind(|r| matches!(r.event, CamEvent::Refreshed { .. }))
        .expect("a Refreshed record");
    assert!(refreshed.warnings.iter().any(|w| w.contains("STEP copy")), "{:?}", refreshed.warnings);
    assert_eq!(refreshed.piece.as_ref().unwrap().sha256, v2_digest);
}

#[test]
fn live_a_step_job_is_refreshed_with_a_new_step_copy() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_DESIGN", "a small single-body SolidCraft design in millimetres, in a format that CamCraft imports") else { return };
    let Some(wide) = sample("PDM_TEST_SC_DESIGN_WIDE", "the same design made wider") else { return };
    // Version 1 is the bracket saved as format 81, which CamCraft refuses, so the job is a STEP job.
    let tmp = tempfile::tempdir().unwrap();
    let design81 = tmp.path().join("Bracket.sc");
    save_81(&design, &design81);
    let (root, server) = bed(&design81, "Bracket.sc");
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p("Project A/Bracket.sc")).unwrap();
    let mut reg = registry(&template, &root.path().join("state"));

    let push = push_to_cam(&ws, &mut reg, &p("CAM"), &p("Project A/Bracket.sc"), None, None).unwrap();
    assert!(push.step_copy.is_some(), "a STEP copy");
    let old_digest = sha256_file(&push.model).unwrap().0;

    // Version 2 is the wide bracket saved as format 81.
    let wide81 = tmp.path().join("Bracket-wide.sc");
    save_81(&wide, &wide81);
    let v2_bytes = std::fs::read(&wide81).unwrap();
    let v2_digest = sha256_bytes(&v2_bytes);
    new_version(&server, "Project A/Bracket.sc", &v2_bytes);

    // The refresh makes a new STEP copy and imports it into the job.
    let done = refresh_jobs(&ws, &mut reg, &p("Project A/Bracket.sc")).unwrap();
    assert_eq!(done.len(), 1, "{done:?}");
    let r = &done[0];
    assert!(r.pinned && r.reimported, "{r:?}");
    assert!(r.note.is_none(), "{:?}", r.note);
    assert!(r.step_copy.is_none(), "{:?}", r.step_copy);

    let records = CamRecords::load(root.path()).unwrap();
    let jobs = records.of_piece(&p("Project A/Bracket.sc"));
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let rec = jobs[0];
    assert!(rec.is_step(), "{rec:?}");
    let step_file = rec.model.to_local(root.path());
    let new_digest = sha256_file(&step_file).unwrap().0;
    assert_eq!(rec.model_sha256, new_digest);
    assert_ne!(new_digest, old_digest, "the STEP copy did not change");
    assert_eq!(rec.version_digest(), v2_digest);
    assert_eq!(sha256_file(&rec.pinned_copy().to_local(root.path())).unwrap().0, v2_digest);

    let (job, _) = job_paths(&p("CAM"), &p("Project A/Bracket.sc"), "camproj").unwrap();
    let job_file = job.to_local(root.path());
    let linked = linked_model(&job_file, &step_file).expect("the job links the new STEP copy");
    assert_eq!(linked["source"]["sha256"].as_str(), Some(rec.model_sha256.as_str()));

    let out = post_job(&ws, &mut reg, None, &job, &root.path().join("Bracket-wide.sbp"), None, None).unwrap();
    let program = std::fs::read(&out.out).unwrap();
    assert!(!program.is_empty(), "the program is empty");
    common::keep(&out.out, "step-refresh-wide.sbp");

    let records = CamRecords::load(root.path()).unwrap();
    let refreshed = records
        .outbox
        .iter()
        .map(|o| &o.record)
        .rfind(|r| matches!(r.event, CamEvent::Refreshed { .. }))
        .expect("a Refreshed record");
    assert!(refreshed.warnings.iter().any(|w| w.contains("STEP copy")), "{:?}", refreshed.warnings);
    assert_eq!(refreshed.piece.as_ref().unwrap().sha256, v2_digest);
}
