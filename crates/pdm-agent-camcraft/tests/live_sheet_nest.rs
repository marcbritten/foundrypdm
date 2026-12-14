//! A sheet job whose plan leaves out `sheet` (TK2), with the CamCraft installed on this computer and
//! no window (2026-11-30). Skipped unless `PDM_LIVE_CAMCRAFT` is set and these name files:
//! - `PDM_TEST_SHEET_TEMPLATE`: a template with a machine, a post and a 3/8 in (9.525 mm) bit;
//! - `PDM_TEST_WIDE_DXF`: a PDM nest of two parts at 9.7 mm (its record: 9.599 mm).
//!
//! The sheet's size comes from its DXF's STOCK border, and its thickness from `Sheet 1.nest`
//! beside it. The 19.0 mm thickness is the one live_sheet_gap.rs uses for this sheet (a test value).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod common;

const LENGTH: f64 = 2438.4;
const WIDTH: f64 = 1219.2;
const THICKNESS: f64 = 19.0;

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn file(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_file())
}

fn outlines(features: &Value) -> Vec<String> {
    features["chains"].as_array().unwrap().iter().filter(|c| c["role"] == "outline").map(|c| c["id"].as_str().unwrap().to_owned()).collect()
}

/// A copy of the nest in `dir` as `Sheet 1.dxf`, with `Sheet 1.nest` saying `thickness`.
fn nest_in(dir: &Path, wide: &Path, thickness: f64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let dxf = dir.join("Sheet 1.dxf");
    std::fs::copy(wide, &dxf).unwrap();
    let side = json!({"nest": "test-nest", "name": "Wide", "sheet": 1, "thickness_mm": thickness, "material": null });
    std::fs::write(dir.join("Sheet 1.nest"), side.to_string()).unwrap();
    dxf
}

#[test]
fn the_sheet_size_and_thickness_come_from_the_nest_when_the_plan_leaves_them_out() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let (Some(template), Some(wide)) = (file("PDM_TEST_SHEET_TEMPLATE"), file("PDM_TEST_WIDE_DXF")) else {
        eprintln!("skipped: PDM_TEST_SHEET_TEMPLATE and PDM_TEST_WIDE_DXF must name files");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"max\", y = \"min\", z = \"min\" }}\nunits = \"in\"\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\nhold = {{ tabs = {{ width = 0.25, height = 0.15 }}, by_size = [{{ up_to = 6, tabs = 4 }}, {{ tabs = 6 }}], vacuum_when = {{ longer_than = 18, wider_than = 6 }} }}\ncut_out = {{ ramp_angle = 3, ramp_feed = 100 }}\n",
        state = toml(&dir.path().join("state")),
        template = toml(&template),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);

    // 1. The sheet, read with no `sheet` in the request: size from STOCK, thickness from the nest.
    let dxf = nest_in(&dir.path().join("Wide"), &wide, THICKNESS);
    let f = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf)})).unwrap();
    let note = &f["sheet"];
    eprintln!("sheet note: {note}");
    assert!((note["length_mm"].as_f64().unwrap() - LENGTH).abs() < 0.01, "{note}");
    assert!((note["width_mm"].as_f64().unwrap() - WIDTH).abs() < 0.01, "{note}");
    assert!((note["thickness_mm"].as_f64().unwrap() - THICKNESS).abs() < 1e-9, "{note}");
    assert_eq!(note["size_from"], json!("the STOCK border"), "{note}");
    assert!(note["thickness_from"].as_str().unwrap().starts_with("the nest"), "{note}");

    // 2. The job, with no `sheet` in the plan: the same bit the gap test cuts the wide nest with.
    let tools = f["tools"].as_array().unwrap();
    let bit = tools
        .iter()
        .filter(|t| (t["diameter"].as_f64().unwrap_or(0.0) - 9.525).abs() < 1e-6)
        .max_by_key(|t| t["name"].as_str().unwrap_or("").to_ascii_lowercase().contains("compression"))
        .unwrap_or_else(|| panic!("the template has no 9.525 mm tool: {tools:?}"))["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = dir.path().join("Wide").join("Wide.camproj");
    let plan = json!({"plan": {"dxf": toml(&dxf), "job": toml(&job), "material": "mdf", "operations": [
        {"kind": "cut_out", "tool": bit, "chains": outlines(&f)}
    ]}});
    let built = c.call(Operation::CamBuildSheetJob, &plan).unwrap();
    assert!(job.is_file(), "{built}");
    assert_eq!(built["sheet"], *note, "the build's sheet note matches the read's: {built}");

    // 3. The program: posted, and not empty.
    let out = dir.path().join("Wide").join("Wide.sbp");
    c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    let program = std::fs::read_to_string(&out).unwrap();
    assert!(!program.trim().is_empty(), "the posted program is empty");
    eprintln!("posted {} lines", program.lines().count());

    // 4. A nest that says 25.0 mm against a plan's 19.0 mm: refused, and the error names both.
    let other = dir.path().join("Thick");
    let dxf25 = nest_in(&other, &wide, 25.0);
    let given = json!({"length": LENGTH, "width": WIDTH, "thickness": THICKNESS});
    let e = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf25), "sheet": given})).unwrap_err().to_string();
    eprintln!("refused: {e}");
    assert!(e.contains("19.000") && e.contains("25.000"), "{e}");
}

#[test]
fn a_router_nest_builds_and_posts_three_verified_programs() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        return;
    }
    let (Some(template), Some(source)) = (file("PDM_TEST_SHEET_TEMPLATE"), file("PDM_TEST_ROUTER_DXF")) else {
        eprintln!("skipped: PDM_TEST_SHEET_TEMPLATE and PDM_TEST_ROUTER_DXF must name files");
        return;
    };
    let mount_tool = std::env::var("PDM_TEST_ROUTER_MOUNT_TOOL").expect("mount end mill in the sheet template");
    let cut_tool = std::env::var("PDM_TEST_ROUTER_CUT_TOOL").expect("cut-out tool in the sheet template");
    let extension = std::env::var("PDM_TEST_ROUTER_EXTENSION").unwrap_or_else(|_| "nc".into());
    let dir = tempfile::tempdir().unwrap();
    let dxf = nest_in(dir.path(), &source, THICKNESS);
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"min\", y = \"min\", z = \"min\" }}\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\nhold = {{ default = \"vacuum\" }}\ncut_out = {{ ramp_angle = 3 }}\n",
        cli = common::cli_line(),
        state = toml(&dir.path().join("state")),
        template = toml(&template),
    )).unwrap();
    let mut connector = CamCraftConnector::from_config(&config.connectors[0]);
    let features = connector.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf)})).unwrap();
    let chains = features["chains"].as_array().unwrap();
    let on = |layer| chains.iter().filter(|c| c["layer"] == layer).map(|c| c["id"].clone()).collect::<Vec<_>>();
    let job = dir.path().join("Router.camproj");
    let built = connector.call(Operation::CamBuildSheetJob, &json!({"plan": {
        "mode": "router_3_stage", "dxf": toml(&dxf), "job": toml(&job),
        "operations": [
            {"kind": "cut_out", "tool": cut_tool, "chains": on("OUTLINE")},
            {"kind": "inside_cut_out", "tool": cut_tool, "chains": on("THROUGH")},
            {"kind": "mount_holes", "tool": mount_tool, "chains": on("MOUNT")},
        ],
    }})).unwrap();
    let programs = built["programs"].as_array().unwrap();
    assert_eq!(programs.len(), 3);
    assert!(built["setup_sheet"].as_str().unwrap().contains("mounting holes"));
    for (n, (stage, suffix)) in programs.iter().zip(pdm_agent_core::cam::ROUTER_STAGES).enumerate() {
        assert_eq!(stage["stage"], n + 1);
        assert_eq!(stage["job"], toml(&dir.path().join(format!("Router-{suffix}.camproj"))));
        assert_eq!(stage["sheet"], features["sheet"]);
        let out = dir.path().join(format!("Router-{suffix}.{extension}"));
        let receipt = connector.call(Operation::CamPost, &json!({"job": stage["job"], "out": toml(&out)})).unwrap();
        assert_eq!(receipt["answer"]["verify"]["ok"], true, "{receipt}");
        assert!(!std::fs::read(&out).unwrap().is_empty());
    }
}
