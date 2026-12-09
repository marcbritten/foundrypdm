//! Sheet jobs against the CamCraft installed on this computer, with no window: read a nested sheet,
//! build a job of holes, a round pocket and a cut-out from a plan, and post it. The round pocket
//! takes the circular route (`sheet.pockets = "circular"`): since CamCraft 0.29.0, `auto` takes the
//! Pocket route, which has its own test below. Skipped unless
//! `PDM_LIVE_CAMCRAFT` is set and `PDM_TEST_SHEET_TEMPLATE` (a template with a machine, a post and
//! tools) and `PDM_TEST_SHEET_DXF` (a 2438.4 x 1219.2 nest whose layers are STOCK, OUTLINE, THROUGH
//! and one DEPTH_6.35 circle) name files that are there. `PDM_TEST_SHEET_TOOL` names the tool.
//! `PDM_TEST_CAMCRAFT_CLI` names another camcraft-cli to run, for example a build of CamCraft main.
//!
//! The sheet, the allowance, the tabs and the tool are test values, not shop data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod common;
use common::{cutting_points, farthest_outside, part_boxes, plunge_speeds, ramp_angles};

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn file(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_file())
}

#[test]
fn read_plan_build_and_post_a_sheet() {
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
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"max\", y = \"min\", z = \"min\" }}\nunits = \"in\"\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\npockets = \"circular\"\nhold = {{ tabs = {{ width = 0.25, height = 0.15 }}, by_size = [{{ up_to = 6, tabs = 4 }}, {{ tabs = 6 }}], vacuum_when = {{ longer_than = 18, wider_than = 6 }} }}\ncut_out = {{ ramp_angle = 3 }}\nplunge = {{ feed = 50 }}\n",
        state = toml(&dir.path().join("state")),
        template = toml(&template),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);
    let ops = c.operations();
    assert!(ops.contains(&Operation::CamSheetFeatures) && ops.contains(&Operation::CamBuildSheetJob), "{ops:?} / {:?}", c.status());

    let sheet = json!({"length": 2438.4, "width": 1219.2, "thickness": 19.0});
    let features = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf), "sheet": sheet})).unwrap();
    let chains = features["chains"].as_array().unwrap();
    let ids = |f: &dyn Fn(&Value) -> bool| -> Vec<String> { chains.iter().filter(|c| f(c)).map(|c| c["id"].as_str().unwrap().to_owned()).collect() };
    let holes = ids(&|c| c["layer"] == "THROUGH" && c["circle_diameter"].as_f64().is_some_and(|d| d > 6.4));
    let pockets = ids(&|c| c["layer"].as_str().is_some_and(|l| l.starts_with("DEPTH_")));
    let outlines = ids(&|c| c["role"] == "outline");
    assert!(!holes.is_empty() && pockets.len() == 1 && !outlines.is_empty(), "{features}");

    // A plan that breaks the rules is refused, and names why.
    let job = dir.path().join("Sheet 1").join("Sheet 1.camproj");
    let bad = json!({"plan": {"dxf": toml(&dxf), "job": toml(&job), "sheet": sheet, "operations": [
        {"kind": "pocket", "tool": tool, "chains": pockets, "depth": 3.0}
    ]}});
    let e = c.call(Operation::CamBuildSheetJob, &bad).unwrap_err().to_string();
    assert!(e.contains("the model says 6.35 mm"), "{e}");
    assert!(!job.exists());

    let plan = json!({"plan": {"dxf": toml(&dxf), "job": toml(&job), "sheet": sheet, "operations": [
        {"kind": "cut_out", "tool": tool, "chains": outlines},
        {"kind": "pocket", "tool": tool, "chains": pockets},
        {"kind": "holes", "tool": tool, "chains": holes},
    ]}});
    let built = c.call(Operation::CamBuildSheetJob, &plan).unwrap();
    assert_eq!(built["pockets"], "circular", "{built}");
    let names: Vec<&str> = built["operations"].as_array().unwrap().iter().map(|o| o["name"].as_str().unwrap()).collect();
    // The test bands (inches): up to 6: 4 tabs, over 6: 6 tabs; over 18 long and 6 wide: vacuum alone;
    // smallest first. The test nest's parts: 300 x 200 mm (6 tabs), 500 x 300 L and 600 x 400 (vacuum).
    assert_eq!(names, ["Holes 1", "Pocket 1", "Cut out 1", "Cut out 2"], "{built}");
    let ops = built["operations"].as_array().unwrap();
    assert!((ops[0]["below_sheet_mm"].as_f64().unwrap() - 0.5).abs() < 1e-9, "{built}");
    let holds: Vec<(String, Value)> = ops[2..].iter().map(|o| (o["hold"].as_str().unwrap().to_owned(), o["tabs"].clone())).collect();
    assert_eq!(holds, [("tabs".to_owned(), json!(6)), ("vacuum".to_owned(), Value::Null)], "{built}");
    assert!(job.is_file());

    let out = dir.path().join("Sheet 1").join("Sheet 1.sbp");
    let posted = c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    let program = std::fs::read_to_string(&out).unwrap();
    common::keep(&out, "live_sheet.sbp");
    common::keep(&job, "live_sheet.camproj");
    eprintln!("posted {} lines: {posted}", program.lines().count());
    for op in names {
        assert!(program.contains(&format!("' {op} - ")), "{op} is in the program");
    }
    // The pocket floor: 19 mm sheet, Z zero on the bed, 6.35 mm deep.
    assert!(program.contains(", 12.65"), "the pocket goes to Z 12.65");
    // Cut-outs (2026-11-27): no lead and a 3° ramp along the cut, also with tabs, a small part and an
    // L-shaped part (this sheet has no inside cut-out): every cutting move stays within the bit's radius of a part.
    let radius = features["tools"].as_array().unwrap().iter().find(|t| t["name"] == tool.as_str()).unwrap()["diameter"].as_f64().unwrap() / 2.0;
    let (points, moves, _) = cutting_points(&program, 19.0, &["Cut out", "Inside cut-outs"]);
    let worst = farthest_outside(&points, &part_boxes(&features, 2438.4, 1219.2));
    let ramps = ramp_angles(&moves);
    eprintln!("cut-outs: {} cutting points, the farthest {worst:.3} mm outside a part's box (radius {radius:.3}); {} ramps at {:?}", points.len(), ramps.len(), ramps.iter().map(|a| (a * 100.0).round() / 100.0).collect::<Vec<_>>());
    assert!(!points.is_empty() && worst <= radius + 0.05, "a cut-out move {worst:.3} mm off the parts");
    assert!(!ramps.is_empty() && ramps.iter().all(|a| (a - 3.0).abs() < 0.1), "ramps at 3°: {ramps:?}");
    // Straight plunges (2026-11-27): into the holes and the pocket, and back down after a tab, all
    // at the shop's plunge feed (50 in/min here, a test value: 21.167 mm/s), none at CamCraft's own
    // 5 mm/s. The cut-outs without tabs ramp in, so they have none.
    assert!(ops.iter().all(|o| o["plunge"]["feed_mm_min"] == json!(1270.0)), "{built}");
    let plunges = plunge_speeds(&program);
    eprintln!("straight plunges: {:?}", plunges.iter().map(|(s, v)| (s.as_str(), v.len())).collect::<Vec<_>>());
    for sec in ["Holes 1", "Pocket 1", "Cut out 1"] {
        let v = plunges.get(sec).unwrap_or_else(|| panic!("{sec} has straight plunges: {plunges:?}"));
        assert!(!v.is_empty() && v.iter().all(|z| (z - 1270.0 / 60.0).abs() < 0.01), "{sec} plunges at 21.167 mm/s: {v:?}");
    }
    // A second build over the same job is refused.
    assert!(c.call(Operation::CamBuildSheetJob, &plan).unwrap_err().to_string().contains("never built over"));
}

/// The pocket route: every DEPTH_ contour of the sheet in one 2D Pocket. It needs a CamCraft with
/// PR #5029 (0.29.0, or a build of main after it), so it is skipped unless `PDM_TEST_POCKET_ROUTE=1`.
#[test]
fn a_live_sheet_job_pockets_on_the_pocket_route() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() || std::env::var("PDM_TEST_POCKET_ROUTE").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 and PDM_TEST_POCKET_ROUTE=1 (CamCraft 0.29.0 or a build of main after PR #5029)");
        return;
    }
    let (Some(template), Some(dxf)) = (file("PDM_TEST_SHEET_TEMPLATE"), file("PDM_TEST_SHEET_DXF")) else {
        eprintln!("skipped: PDM_TEST_SHEET_TEMPLATE and PDM_TEST_SHEET_DXF must name files");
        return;
    };
    let tool = std::env::var("PDM_TEST_SHEET_TOOL").expect("PDM_TEST_SHEET_TOOL names a tool of the template");
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"max\", y = \"min\", z = \"min\" }}\nunits = \"in\"\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\npockets = \"pocket\"\nhold = {{ tabs = {{ width = 0.25, height = 0.15 }}, by_size = [{{ up_to = 6, tabs = 4 }}, {{ tabs = 6 }}], vacuum_when = {{ longer_than = 18, wider_than = 6 }} }}\ncut_out = {{ ramp_angle = 3 }}\nplunge = {{ feed = 50 }}\n",
        state = toml(&dir.path().join("state")),
        template = toml(&template),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);

    let sheet = json!({"length": 2438.4, "width": 1219.2, "thickness": 19.0});
    let features = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&dxf), "sheet": sheet})).unwrap();
    let pockets: Vec<String> = features["chains"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["layer"].as_str().is_some_and(|l| l.starts_with("DEPTH_")))
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!pockets.is_empty(), "{features}");

    let job = dir.path().join("Sheet 1").join("Sheet 1.camproj");
    let plan = json!({"plan": {"dxf": toml(&dxf), "job": toml(&job), "sheet": sheet, "operations": [
        {"kind": "pocket", "tool": tool, "chains": pockets}
    ]}});
    let built = c.call(Operation::CamBuildSheetJob, &plan).unwrap();
    assert_eq!(built["pockets"], "pocket", "{built}");
    assert_eq!(built["operations"][0]["name"], "Pocket 1", "{built}");

    let out = dir.path().join("Sheet 1").join("Sheet 1.sbp");
    c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    let program = std::fs::read_to_string(&out).unwrap();
    common::keep(&out, "live_sheet_pocket_route.sbp");
    assert!(program.contains("' Pocket 1 - "), "the pocket is in the program");
    // The pocket floor: 19 mm sheet, Z zero on the bed, 6.35 mm deep.
    assert!(program.contains(", 12.65"), "the pocket goes to Z 12.65");
}
