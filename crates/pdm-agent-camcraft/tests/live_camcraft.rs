//! The CamCraft connector against the CamCraft installed on this computer, with no window: build a
//! job from a template and a small cube, read its status, post it. Skipped when CamCraft or the
//! template isn't here.
//!
//! The cube, the stock margin, the operation and its tool are test values, not shop data.
//! `PDM_TEST_CAM_TEMPLATE` names the CamCraft job template (a setup and the tool `T1 3/8 Flat`). With
//! no variable, or a variable that names no file, the test skips.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorStatus, Operation};
use pdm_agent_camcraft::cli::CamCraftPrograms;
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::json;
use std::path::{Path, PathBuf};

mod common;

/// A 40 mm cube as an OBJ mesh.
const CUBE: &str = "o cube
v 0 0 0
v 40 0 0
v 40 40 0
v 0 40 0
v 0 0 40
v 40 0 40
v 40 40 40
v 0 40 40
f 1 3 2
f 1 4 3
f 5 6 7
f 5 7 8
f 1 2 6
f 1 6 5
f 2 3 7
f 2 7 6
f 3 4 8
f 3 8 7
f 4 1 5
f 4 5 8
";

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The CamCraft job template that `PDM_TEST_CAM_TEMPLATE` names, when it names a file.
fn template() -> Option<PathBuf> {
    let t = PathBuf::from(std::env::var_os("PDM_TEST_CAM_TEMPLATE")?);
    t.is_file().then_some(t)
}

#[test]
fn build_status_and_post_with_no_window() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let programs = CamCraftPrograms::locate(common::cli_path().as_deref(), None);
    let Ok(version) = programs.version() else {
        eprintln!("skipped: no camcraft-cli here");
        return;
    };
    let Some(template) = template() else {
        eprintln!("skipped: set PDM_TEST_CAM_TEMPLATE to a CamCraft job template with a setup and the tool `T1 3/8 Flat`");
        return;
    };
    eprintln!("CamCraft {version}, template {}", template.display());

    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model").join("cube.obj");
    std::fs::create_dir_all(model.parent().unwrap()).unwrap();
    std::fs::write(&model, CUBE).unwrap();
    let job = dir.path().join("cube.camproj");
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
"#,
        template = toml(&template),
        state = toml(&dir.path().join("state")),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);
    let status = c.status();
    eprintln!("status: {status:?}");
    assert!(!matches!(status, ConnectorStatus::Off(_)));
    assert!(c.operations().contains(&Operation::CamBuildJob));

    let built = c.call(Operation::CamBuildJob, &json!({"model": toml(&model), "job": toml(&job)})).unwrap();
    eprintln!("built: {built}");
    assert!(job.is_file());
    assert_eq!(built["camcraft"], version.to_string());
    // The machine is read after the save, from CamCraft (it was the file's header before).
    assert!(built["machine"].as_str().is_some_and(|m| m.ends_with(".mch")), "{built}");

    // Never built over.
    match c.call(Operation::CamBuildJob, &json!({"model": toml(&model), "job": toml(&job)})) {
        Err(ConnectorError::Failed(why)) => assert!(why.contains("never built over"), "{why}"),
        other => panic!("{other:?}"),
    }

    // What the saved job reads when posted: the template's post by file, and its machine copy.
    let files = c.call(Operation::CamJobFiles, &json!({"job": toml(&job)})).unwrap();
    eprintln!("files: {files}");
    assert_eq!(files["problems"], json!([]), "{files}");
    // The template's own post, by file, is the one the cube job posts with: read from the template file.
    let template_json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&template).unwrap()).unwrap();
    let template_post = template_json["post"]["file"].as_str().expect("the template names its post by file").to_string();
    // The template declares one setup, `Setup1`, which posts with the template's post.
    assert_eq!(files["posts"], json!([{"setup": "Setup1", "kind": "file", "path": template_post}]), "{files}");
    assert_eq!(files["machines"][0]["embedded"], true, "{files}");

    let status = c.call(Operation::CamJobStatus, &json!({"job": toml(&job)})).unwrap();
    eprintln!("status: {status}");
    assert_eq!(status["open_in_window"], false);
    assert!(status["machine"].as_str().is_some_and(|m| m.ends_with(".mch")), "{status}");
    let ops = status["operations"].as_array().expect("operations");
    assert!(ops.iter().any(|o| o["name"] == "Face1"), "{status}");

    let out = dir.path().join("cube.nc");
    // With a test-only RPM inside the post's range, the post goes through.
    let posted = c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    eprintln!("posted: {posted}");
    assert!(out.is_file());
    assert_eq!(posted["answer"]["ok"], true, "{posted}");

    // The same job posted again gives the same bytes: the script is deterministic.
    let again = dir.path().join("again").join("cube.nc");
    std::fs::create_dir_all(again.parent().unwrap()).unwrap();
    c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&again)})).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&again).unwrap());
}
