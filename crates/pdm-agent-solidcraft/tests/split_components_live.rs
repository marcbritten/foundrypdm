//! The model split of designs with components and placed copies, on the installed
//! `solidcraft-cli`. Each design is built at test time from a build script in
//! `tests/fixtures/split-components`, with `solidcraft-cli run <script> --save <file>`, and then
//! split. Each test needs `PDM_LIVE_SOLIDCRAFT=1`; without it the test prints a skip line and
//! passes. `PDM_SOLIDCRAFT_CLI` names the CLI (default `solidcraft-cli`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::split::flow::{InstalledCli, SplitReport, split_design};

/// The `solidcraft-cli` program: `PDM_SOLIDCRAFT_CLI`, else `solidcraft-cli` on the path.
fn cli_program() -> PathBuf {
    std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"))
}

fn holder() -> Holder {
    Holder {
        user: "designer".into(),
        host: "PC1".into(),
    }
}

/// Whether the live tests run. Else it prints the skip line.
fn live() -> bool {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the component split on solidcraft-cli");
    false
}

/// Build the design of the script `fixture` (a file in `tests/fixtures/split-components`) into a
/// new folder. The folder is returned with the design file, and it stays until the caller drops it.
fn build(fixture: &str, stem: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join(format!("{stem}.sc"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split-components").join(fixture);
    let result = std::process::Command::new(cli_program())
        .arg("run")
        .arg(&script)
        .arg("--save")
        .arg(&out)
        .arg("--quiet")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "solidcraft-cli could not build {fixture}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    (dir, out)
}

/// Split the design file `model` in a new PDM. The design is copied in and checked in first.
fn split(model: &Path) -> SplitReport {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let file = model.file_name().unwrap().to_string_lossy().into_owned();
    let design = ProjectPath::new(&format!("Proj/Models/{file}")).unwrap();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let local = ws.local_path(&design);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::copy(model, &local).unwrap();
    ws.add(&design).unwrap();
    let report = split_design(&mut ws, &design, &InstalledCli::new(cli_program())).unwrap();
    let mut paths: Vec<String> = report.parts.iter().map(|p| p.path.to_lowercase()).collect();
    let count = paths.len();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), count, "two parts share a path");
    report
}

/// The parts as (name, count), sorted by name. Each one must be in `expected`, and each one of
/// `expected` must be in the report.
fn assert_parts(report: &SplitReport, expected: &[(&str, usize)]) {
    let mut actual: Vec<(String, usize)> = report.parts.iter().map(|p| (p.name.clone(), p.count)).collect();
    actual.sort();
    let mut wanted: Vec<(String, usize)> = expected.iter().map(|(n, c)| (n.to_string(), *c)).collect();
    wanted.sort();
    assert_eq!(actual, wanted, "parts differ: {report:?}");
}

/// The state and the reason of the body named `name`.
fn body_state<'a>(report: &'a SplitReport, name: &str) -> (&'a str, Option<&'a str>) {
    let body = report
        .bodies
        .iter()
        .find(|b| b.name == name)
        .unwrap_or_else(|| panic!("no body named {name}: {report:?}"));
    (body.state.as_str(), body.reason.as_deref())
}

#[test]
fn live_components_with_purchased_and_placed_copies() {
    if !live() {
        return;
    }
    let (_dir, model) = build("p3.json", "p3");
    let report = split(&model);
    assert_parts(
        &report,
        &[
            ("Ell", 2),
            ("Rect", 2),
            ("Normal", 1),
            ("SH-1", 1),
            ("SH-2", 1),
            ("RootPanel", 1),
        ],
    );
    assert_eq!(body_state(&report, "Bought"), ("skipped", Some("purchased part")));
    assert_eq!(body_state(&report, "Ref"), ("skipped", Some("reference part")));
    let placed = report
        .bodies
        .iter()
        .find(|b| b.name.starts_with("Normal (") && b.state == "skipped")
        .unwrap_or_else(|| panic!("no skipped placement of Normal: {report:?}"));
    assert_eq!(placed.reason.as_deref(), Some("purchased placement"));
    let root = report.parts.iter().find(|p| p.name == "RootPanel").unwrap();
    assert!(root.part_number.is_none(), "RootPanel: {root:?}");
    assert_eq!(root.material, "Aluminum");
}

#[test]
fn live_placed_copies_of_an_edge_design() {
    if !live() {
        return;
    }
    let (_dir, model) = build("edge.json", "edge");
    let report = split(&model);
    assert_parts(
        &report,
        &[
            ("P1", 2),
            ("P2", 2),
            ("PanelA", 1),
            ("PanelB", 1),
            ("Inner", 1),
            ("Ell", 1),
            ("Ell (2)", 1),
        ],
    );
    let mirrored = report.parts.iter().filter(|p| p.mirror_of.is_some()).count();
    assert_eq!(mirrored, 1, "one part has the mirror note: {report:?}");
}

#[test]
fn live_an_opposite_hand_copy_of_a_component() {
    if !live() {
        return;
    }
    let (_dir, model) = build("p3b.json", "p3b");
    let report = split(&model);
    assert_parts(&report, &[("Ell", 1), ("Ell (mirror)", 1)]);
    let mirrored: Vec<&str> = report
        .parts
        .iter()
        .filter(|p| p.mirror_of.is_some())
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(mirrored.len(), 1, "one part has the mirror note: {report:?}");
}

#[test]
fn live_counts_from_placements_and_bill_of_materials_quantity() {
    if !live() {
        return;
    }
    let (_dir, model) = build("p4.json", "p4");
    let report = split(&model);
    assert_parts(
        &report,
        &[
            ("CompA", 1),
            ("CompB", 1),
            ("CompC", 1),
            ("CompD", 1),
            ("Del", 2),
            ("Leaf", 2),
            ("Qty", 4),
        ],
    );
}
