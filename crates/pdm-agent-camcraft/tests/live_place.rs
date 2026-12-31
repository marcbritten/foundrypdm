//! The placement check for CamCraft, against the CamCraft and SolidCraft installed on this computer
//! (2026-12-12). The SolidCraft connector measures the bodies of the design with `solidcraft-cli eval`, and
//! CamCraft must import the model where the design puts it. A design that CamCraft 0.31.0 imports with a
//! linked part at z 20 keeps the part at z 0, so the job is refused before it is saved. A design that a
//! current CamCraft gets right is built as before.
//!
//! Skipped unless `PDM_LIVE_CAMCRAFT` is set, `PDM_LIVE_SOLIDCRAFT` is `1`, a `camcraft-cli` answers and
//! `PDM_TEST_CAM_TEMPLATE` names a CamCraft job template. Each test also needs its own design variable:
//! `PDM_TEST_SC_PLACE_PART`, `PDM_TEST_SC_PLACE_LINK_ONE`, `PDM_TEST_SC_PLACE_LINK_TWO`,
//! `PDM_TEST_SC_PLACE_OLD_LINK_ONE` or `PDM_TEST_SC_PLACE_OLD_IN_COMPONENT`, or `PDM_TEST_SC_REBUILT_DESIGN`
//! (a design that the CLI rebuilds with another shape than its saved bodies). `PDM_SOLIDCRAFT_CLI` names the
//! `solidcraft-cli` to run (default: on the PATH). The build steps and the tool are test values, not shop data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_camcraft::cli::CamCraftPrograms;
use pdm_agent_camcraft::connector::CamCraftConnector;
use pdm_agent_core::cam::{CamError, CamRecords, job_paths, push_to_cam};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{CHECK_PLACE_STEP, Connector, ConnectorError, Operation};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::connector::SolidCraftConnector;
use serde_json::json;
use std::path::{Path, PathBuf};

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

/// The CamCraft connector configuration, with the SolidCraft connector when `with_solidcraft` is set.
fn config(template: &Path, state: &Path, with_solidcraft: bool) -> AgentConfig {
    config_with(template, state, with_solidcraft, "")
}

/// [`config`], with `solidcraft_extra` as more lines of the SolidCraft connector table. Each line ends with a newline,
/// for example `rebuilt_bodies = "refuse"`.
fn config_with(template: &Path, state: &Path, with_solidcraft: bool, solidcraft_extra: &str) -> AgentConfig {
    let solidcraft = if with_solidcraft { format!("\n[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\ncli = \"{}\"\n{solidcraft_extra}", toml(&sc_cli())) } else { String::new() };
    AgentConfig::from_toml(&format!(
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
{solidcraft}"#,
        template = toml(template),
        state = toml(state),
        cli = common::cli_line(),
    ))
    .unwrap()
}

/// The CamCraft connector and the SolidCraft connector, from one configuration, with `solidcraft_extra` in the
/// SolidCraft connector table (see [`config_with`]).
fn registry_with(template: &Path, state: &Path, solidcraft_extra: &str) -> Registry {
    let config = config_with(template, state, true, solidcraft_extra);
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

/// Push the design at `Project A/<name>` to a CAM job, with the CamCraft and SolidCraft connectors.
fn push(design: &Path, name: &str, template: &Path) -> Result<pdm_agent_core::cam::CamPush, pdm_agent_core::cam::CamError> {
    push_with(design, name, template, "").0
}

/// [`push`], with `solidcraft_extra` in the SolidCraft connector table. It also gives the folder of the run, so a
/// test can look at the files that the run left (the job folder of a refused build holds none of the design).
fn push_with(design: &Path, name: &str, template: &Path, solidcraft_extra: &str) -> (Result<pdm_agent_core::cam::CamPush, CamError>, tempfile::TempDir) {
    let (root, server) = bed(design, name);
    let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
    ws.add(&p(&format!("Project A/{name}"))).unwrap();
    let mut reg = registry_with(template, &root.path().join("state"), solidcraft_extra);
    let result = push_to_cam(&ws, &mut reg, &p("CAM"), &p(&format!("Project A/{name}")), None, None);
    // The job file of a refused build must not be there.
    if result.is_err() {
        let (job, _) = job_paths(&p("CAM"), &p(&format!("Project A/{name}")), "camproj").unwrap();
        assert!(!job.to_local(root.path()).exists(), "no job file");
        let records = CamRecords::load(root.path()).unwrap();
        assert!(records.jobs.is_empty(), "{:?}", records.jobs);
    }
    (result, root)
}

/// The design of the rebuilt-bodies tests: a SolidCraft design that the CLI rebuilds with another shape.
fn rebuilt_design() -> Option<PathBuf> {
    sample("PDM_TEST_SC_REBUILT_DESIGN", "a SolidCraft design that the installed solidcraft-cli rebuilds with another shape")
}

#[test]
fn live_one_body_builds_as_before() {
    let Some(template) = live() else { return };
    let Some(part) = sample("PDM_TEST_SC_PLACE_PART", "a SolidCraft design with one body, 40 x 30 x 10 mm at the origin") else { return };
    let push = push(&part, "Part.sc", &template).unwrap();
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
}

#[test]
fn live_a_linked_part_gets_a_flat_step_copy_in_its_place() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_PLACE_LINK_ONE", "a SolidCraft 0.62.0 design that links one part at z 20") else { return };
    let push = push(&design, "LinkOne.sc", &template).unwrap();
    assert!(push.step_copy.is_some(), "a STEP copy was made");
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
}

#[test]
fn live_two_placed_copies_get_one_flat_step_copy() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_PLACE_LINK_TWO", "a SolidCraft 0.62.0 design that links one part two times, at x 0 and x 60") else { return };
    let push = push(&design, "LinkTwo.sc", &template).unwrap();
    assert!(push.step_copy.is_some(), "a STEP copy was made");
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
}

#[test]
fn live_an_old_design_with_a_linked_part_is_refused() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_PLACE_OLD_LINK_ONE", "a design saved by SolidCraft 0.50.0 that links one part at z 20, which CamCraft 0.31.0 reads itself") else {
        return;
    };
    let e = push(&design, "LinkOne.sc", &template).unwrap_err();
    let text = e.to_string();
    eprintln!("refused: {text}");
    assert!(text.contains("check model place"), "{text}");
    assert!(text.contains("z 20..30"), "{text}");
    assert!(text.contains("z 0..10"), "{text}");
}

#[test]
fn live_an_old_design_with_a_moved_component_is_refused() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_PLACE_OLD_IN_COMPONENT", "a design saved by SolidCraft 0.50.0 with its body in a component moved by z 20") else {
        return;
    };
    let e = push(&design, "InComponent.sc", &template).unwrap_err();
    let text = e.to_string();
    eprintln!("refused: {text}");
    assert!(text.contains("check model place"), "{text}");
    assert!(text.contains("z 20..30"), "{text}");
    assert!(text.contains("z 0..10"), "{text}");
}

#[test]
fn live_a_refresh_that_camcraft_misplaces_keeps_the_job() {
    let Some(template) = live() else { return };
    let Some(design) = sample("PDM_TEST_SC_PLACE_OLD_LINK_ONE", "a design saved by SolidCraft 0.50.0 that links one part at z 20, which CamCraft 0.31.0 reads itself") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a").join("linkone.sc");
    let b = dir.path().join("b").join("linkone.sc");
    for file in [&a, &b] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::copy(&design, file).unwrap();
    }
    // The CamCraft connector alone: no SolidCraft, so the refresh gets the check's box and nothing else.
    let config = config(&template, &dir.path().join("state"), false);
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);
    let job = dir.path().join("job").join("linkone.camproj");
    c.call(Operation::CamBuildJob, &json!({"job": toml(&job), "model": toml(&a)})).unwrap();
    let saved = std::fs::read(&job).unwrap();

    let sha = sha256_file(&b).unwrap().0;
    let expect = json!({"min": [0, 0, 20], "max": [40, 30, 30], "tolerance_mm": 0.01});
    let e = c
        .call(Operation::CamRefreshModel, &json!({"job": toml(&job), "model": toml(&b), "sha256": sha, "linked": toml(&a), "expect_bounds": expect}))
        .unwrap_err();
    eprintln!("refused: {e}");
    assert!(matches!(&e, ConnectorError::StepFailed { step, .. } if step == CHECK_PLACE_STEP), "{e:?}");
    assert_eq!(std::fs::read(&job).unwrap(), saved, "the job's bytes did not change");
}

/// A SolidCraft design that the CLI rebuilds with another shape. With the default `warn` setting the build goes on
/// with no place check, and the note says so. Only with `PDM_LIVE_CAMCRAFT` and its other live conditions, and
/// with `PDM_TEST_SC_REBUILT_DESIGN` naming that design.
#[test]
fn live_a_rebuilt_design_builds_with_no_place_check_and_a_note() {
    let Some(template) = live() else { return };
    let Some(design) = rebuilt_design() else { return };
    let push = push(&design, "Rebuilt.sc", &template).unwrap();
    let note = push.rebuilt.clone().unwrap_or_default();
    eprintln!("note: {note}");
    assert!(note.contains("did not check"), "{note}");
    assert!(note.contains("SolidCraft said:"), "{note}");
    assert!(push.place_note.is_none(), "{:?}", push.place_note);
}

/// The same design with `rebuilt_bodies = "refuse"`: the build stops, and no job or pinned copy of the design is left.
/// Only under the same conditions as the test above.
#[test]
fn live_a_rebuilt_design_is_refused_with_refuse() {
    let Some(template) = live() else { return };
    let Some(design) = rebuilt_design() else { return };
    let (result, root) = push_with(&design, "Rebuilt.sc", &template, "rebuilt_bodies = \"refuse\"\n");
    let e = result.unwrap_err();
    eprintln!("refused: {e}");
    match &e {
        CamError::Rebuilt(note) => assert!(note.contains("builds or refreshes no CAM job"), "{note}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let (_, model) = job_paths(&p("CAM"), &p("Project A/Rebuilt.sc"), "camproj").unwrap();
    assert!(!model.to_local(root.path()).exists(), "the job folder holds a pinned copy of the design");
}
