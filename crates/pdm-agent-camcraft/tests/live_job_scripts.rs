//! The job scripts against the CamCraft installed on this computer, with no window.
//!
//! - A sheet job posted by `camcraft-cli process` and by the connector's post script gives the
//!   same bytes. The job file does not change.
//! - A job that does not verify clean is refused through the script, and no program is left at
//!   `out`.
//!
//! Skipped unless `PDM_LIVE_CAMCRAFT` is set. The byte test also needs `PDM_TEST_SHEET_TEMPLATE`,
//! `PDM_TEST_SHEET_DXF` and `PDM_TEST_SHEET_TOOL`. The refusal test needs `PDM_TEST_CAM_TEMPLATE`.
//! The sheet, the cube, the tool and the RPM are test values, not shop data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, ConnectorError, Operation};
use pdm_agent_camcraft::cli::CamCraftPrograms;
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn file(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_file())
}

/// The connector with the sheet settings of `live_sheet`, on the sheet template.
fn sheet_connector(state: &Path, template: &Path) -> CamCraftConnector {
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"max\", y = \"min\", z = \"min\" }}\nunits = \"in\"\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\nhold = {{ tabs = {{ width = 0.25, height = 0.15 }}, by_size = [{{ up_to = 6, tabs = 4 }}, {{ tabs = 6 }}], vacuum_when = {{ longer_than = 18, wider_than = 6 }} }}\ncut_out = {{ ramp_angle = 3 }}\nplunge = {{ feed = 50 }}\n",
        state = toml(state),
        template = toml(template),
        cli = common::cli_line(),
    ))
    .unwrap();
    CamCraftConnector::from_config(&config.connectors[0])
}

#[test]
fn a_sheet_posted_through_the_script_matches_process_byte_for_byte() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let (Some(template), Some(dxf)) = (file("PDM_TEST_SHEET_TEMPLATE"), file("PDM_TEST_SHEET_DXF")) else {
        eprintln!("skipped: PDM_TEST_SHEET_TEMPLATE and PDM_TEST_SHEET_DXF must name files");
        return;
    };
    let tool = std::env::var("PDM_TEST_SHEET_TOOL").expect("PDM_TEST_SHEET_TOOL names a tool of the template");
    let dir = tempfile::tempdir().unwrap();
    let mut c = sheet_connector(&dir.path().join("state"), &template);

    let sheet = json!({"length": 2438.4, "width": 1219.2, "thickness": 19.0});
    let features = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf), "sheet": sheet})).unwrap();
    let chains = features["chains"].as_array().unwrap();
    let ids = |f: &dyn Fn(&Value) -> bool| -> Vec<String> { chains.iter().filter(|c| f(c)).map(|c| c["id"].as_str().unwrap().to_owned()).collect() };
    let holes = ids(&|c| c["layer"] == "THROUGH" && c["circle_diameter"].as_f64().is_some_and(|d| d > 6.4));
    let pockets = ids(&|c| c["layer"].as_str().is_some_and(|l| l.starts_with("DEPTH_")));
    let outlines = ids(&|c| c["role"] == "outline");
    assert!(!holes.is_empty() && pockets.len() == 1 && !outlines.is_empty(), "{features}");

    let job = dir.path().join("Sheet 1").join("Sheet 1.camproj");
    let plan = json!({"plan": {"dxf": toml(&dxf), "job": toml(&job), "sheet": sheet, "operations": [
        {"kind": "cut_out", "tool": tool, "chains": outlines},
        {"kind": "pocket", "tool": tool, "chains": pockets},
        {"kind": "holes", "tool": tool, "chains": holes},
    ]}});
    c.call(Operation::CamBuildSheetJob, &plan).unwrap();
    let job_before = std::fs::read(&job).unwrap();

    // What the saved job reads when posted: its shop post by file, and its machine.
    let files = c.call(Operation::CamJobFiles, &json!({"job": toml(&job)})).unwrap();
    eprintln!("files: {files}");
    assert_eq!(files["problems"], json!([]), "{files}");
    assert_eq!(files["posts"].as_array().unwrap().len(), 1, "{files}");
    assert_eq!(files["posts"][0]["kind"], "file", "{files}");
    assert!(files["posts"][0]["path"].as_str().unwrap().to_ascii_lowercase().ends_with(".cps"), "{files}");
    assert_eq!(files["machines"][0]["embedded"], true, "{files}");

    // The way the agent posted before: `camcraft-cli process <job> -o <a>`, run directly.
    let a = dir.path().join("a").join("Sheet 1.sbp");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    let mut process = Command::new(CamCraftPrograms::locate(common::cli_path().as_deref(), None).cli);
    process.arg("process").arg(&job).arg("-o").arg(&a);
    let process = process.output().unwrap();
    assert!(process.status.success(), "process: {}", String::from_utf8_lossy(&process.stderr));

    // The same job through the connector's post script.
    let b = dir.path().join("b").join("Sheet 1.sbp");
    std::fs::create_dir_all(b.parent().unwrap()).unwrap();
    let posted = c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&b)})).unwrap();
    eprintln!("posted: {posted}");
    assert_eq!(posted["answer"]["ok"], true, "{posted}");

    let (pa, pb) = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    assert!(!pa.is_empty(), "process wrote a program");
    assert!(pa == pb, "the script's program differs from process: {} bytes against {} bytes", pb.len(), pa.len());
    assert!(std::fs::read(&job).unwrap() == job_before, "the post never saves the job");
}

#[test]
fn a_job_that_does_not_verify_clean_is_refused_and_leaves_no_program() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let Some(template) = file("PDM_TEST_CAM_TEMPLATE") else {
        eprintln!("skipped: PDM_TEST_CAM_TEMPLATE must name a file");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model").join("cube.obj");
    std::fs::create_dir_all(model.parent().unwrap()).unwrap();
    std::fs::write(&model, CUBE).unwrap();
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
  {{ tool = "edit_tool", args = {{ name = "T1 3/8 Flat", patch = {{ rpm = 500000 }} }} }},
]
"#,
        template = toml(&template),
        state = toml(&dir.path().join("state")),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);
    // The RPM is above the machine's 30000. CamCraft 0.32.0 refuses it as a limit problem.
    // CamCraft 0.33.0 and later hold it to 30000, and then block the post, because the tool
    // changer of the template's machine takes a lower speed.
    let job = dir.path().join("cube.camproj");
    c.call(Operation::CamBuildJob, &json!({"model": toml(&model), "job": toml(&job)})).unwrap();

    // An older program sits at `out`. The refusal must move it aside and leave nothing at `out`.
    let out = dir.path().join("cube.nc");
    std::fs::write(&out, b"an older program").unwrap();
    let why = match c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})) {
        Err(ConnectorError::Failed(why)) => why,
        other => panic!("{other:?}"),
    };
    eprintln!("refused: {why}");
    // CamCraft 0.32.0 names a limit problem. CamCraft 0.33.0 and later say "post blocked".
    assert!(why.contains("the post was refused") && (why.contains("limit problem") || why.contains("post blocked")), "{why}");
    assert!(!out.exists(), "no program at out");
    let kept = dir.path().join("cube.nc.not-verified");
    assert_eq!(std::fs::read(&kept).unwrap(), b"an older program", "{why}");
}
