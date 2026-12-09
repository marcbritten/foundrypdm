//! The cut-out bit against the gap a PDM nest left between parts, with the CamCraft installed on this
//! computer and no window (2026-11-27). Skipped unless `PDM_LIVE_CAMCRAFT` is set and these name files:
//! - `PDM_TEST_SHEET_TEMPLATE`: a template with a machine, a post and a 3/8 in (9.525 mm) bit;
//! - `PDM_TEST_NARROW_DXF`: a PDM nest of two parts at 6.35 mm spacing (its record: 6.249 mm);
//! - `PDM_TEST_WIDE_DXF`: the same at 9.7 mm (its record: 9.599 mm).
//!
//! The sheets come from the PDM server's own nester. The spacings are test values. The bit is a
//! 3/8 in compression cut-out bit (T2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod common;
use common::{cutting_points, farthest_outside, part_boxes, ramp_angles};

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn file(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_file())
}

fn outlines(features: &Value) -> Vec<String> {
    features["chains"].as_array().unwrap().iter().filter(|c| c["role"] == "outline").map(|c| c["id"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_cut_out_bit_must_fit_the_gap_the_nest_left() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let (Some(template), Some(narrow), Some(wide)) = (file("PDM_TEST_SHEET_TEMPLATE"), file("PDM_TEST_NARROW_DXF"), file("PDM_TEST_WIDE_DXF")) else {
        eprintln!("skipped: PDM_TEST_SHEET_TEMPLATE, PDM_TEST_NARROW_DXF and PDM_TEST_WIDE_DXF must name files");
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
    let sheet = json!({"length": 2438.4, "width": 1219.2, "thickness": 19.0});

    // The nest at 6.35 mm: the agent reads its record, and the 3/8 in bit doesn't fit.
    let f = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&narrow), "sheet": sheet})).unwrap();
    assert_eq!(f["part_gap"]["mm"], json!(6.249), "{}", f["part_gap"]);
    assert!(f["part_gap"]["from"].as_str().unwrap().starts_with("the nest's record"), "{}", f["part_gap"]);
    let tools = f["tools"].as_array().unwrap();
    let bit = tools
        .iter()
        .filter(|t| (t["diameter"].as_f64().unwrap_or(0.0) - 9.525).abs() < 1e-6)
        .max_by_key(|t| t["name"].as_str().unwrap_or("").to_ascii_lowercase().contains("compression"))
        .unwrap_or_else(|| panic!("the template has no 9.525 mm tool: {tools:?}"))["name"]
        .as_str()
        .unwrap()
        .to_owned();
    eprintln!("cut-out bit: {bit}");
    let parts = outlines(&f);
    assert_eq!(parts.len(), 2, "{f}");
    let job = dir.path().join("Narrow").join("Narrow.camproj");
    let plan = json!({"plan": {"dxf": toml(&narrow), "job": toml(&job), "sheet": sheet, "operations": [
        {"kind": "cut_out", "tool": bit, "chains": parts}
    ]}});
    let e = c.call(Operation::CamBuildSheetJob, &plan).unwrap_err().to_string();
    eprintln!("refused: {e}");
    assert!(e.contains("is wider than the 6.249 mm the nest left between parts"), "{e}");
    assert!(e.contains("part spacing of at least 9.626 mm (0.379 in)"), "{e}");
    assert!(!job.exists());

    // The nest at 9.7 mm: 9.599 mm proved, so the bit fits; the job builds and posts.
    let f = c.call(Operation::CamSheetFeatures, &json!({"dxf": toml(&wide), "sheet": sheet})).unwrap();
    assert_eq!(f["part_gap"]["mm"], json!(9.599), "{}", f["part_gap"]);
    let job = dir.path().join("Wide").join("Wide.camproj");
    let plan = json!({"plan": {"dxf": toml(&wide), "job": toml(&job), "sheet": sheet, "material": "mdf", "operations": [
        {"kind": "cut_out", "tool": bit, "chains": outlines(&f)}
    ]}});
    let built = c.call(Operation::CamBuildSheetJob, &plan).unwrap();
    assert_eq!(built["part_gap"]["mm"], json!(9.599), "{built}");
    assert!(job.is_file());
    let out = dir.path().join("Wide").join("Wide.sbp");
    let posted = c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    let program = std::fs::read_to_string(&out).unwrap();
    common::keep(&out, "live_sheet_gap.sbp");
    eprintln!("posted {} lines: {posted}", program.lines().count());
    for op in built["operations"].as_array().unwrap() {
        let name = op["name"].as_str().unwrap();
        assert!(program.contains(&format!("' {name} - ")), "{name} is in the program");
        assert_eq!(op["entry"]["lead"], json!("none"), "{op}");
        assert_eq!(op["entry"]["ramp_angle_deg"], json!(3.0), "{op}");
    }
    // No lead: below the sheet's top every cutting move stays within the bit's radius of a part
    // (a straight lead would run 8 mm past one). Each level starts on a 3° ramp along the cut.
    let radius = 9.525 / 2.0;
    let (points, moves, speeds) = cutting_points(&program, 19.0, &["Cut out", "Inside cut-outs"]);
    assert!(!points.is_empty(), "the program cuts below the top");
    let worst = farthest_outside(&points, &part_boxes(&f, 2438.4, 1219.2));
    eprintln!("{} cutting points; the farthest is {worst:.3} mm outside a part's box (bit radius {radius:.3})", points.len());
    assert!(worst <= radius + 0.05, "a cutting move {worst:.3} mm off the parts: a lead, or a cut outside the kerf");
    let ramps = ramp_angles(&moves);
    eprintln!("ramp moves: {} at {:?} degrees", ramps.len(), ramps.iter().map(|a| (a * 100.0).round() / 100.0).collect::<Vec<_>>());
    assert!(!ramps.is_empty() && ramps.iter().all(|a| (a - 3.0).abs() < 0.1), "ramps at 3°: {ramps:?}");
    // Speeds, mm/s: the ramp at the ramp feed (2540 mm/min), the cut at T2's feed for MDF from the
    // template's tool library (its default row, 5080 mm/min, while it has no MDF row).
    eprintln!("speeds (mm/s): {speeds:?}; feeds: {}", built["operations"][0]["feeds"]);
    let has = |v: f64| speeds.iter().any(|(xy, _)| (xy - v).abs() < 0.01);
    assert!(has(2540.0 / 60.0), "the ramp at 2540 mm/min: {speeds:?}");
    assert!(has(5080.0 / 60.0), "the cut at 5080 mm/min: {speeds:?}");
    assert!(!has(20.0), "never CamCraft's own 1200 mm/min: {speeds:?}");
}
