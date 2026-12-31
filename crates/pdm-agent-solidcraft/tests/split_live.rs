//! The model split on the installed `solidcraft-cli`, on the sample designs named by environment
//! variables: `PDM_TEST_SPLIT_BODIES_1` to `_4`, `PDM_TEST_SC_INCH_DESIGN` and
//! `PDM_TEST_SC_INCH_PARTS_MAP`, and `PDM_TEST_SC_REBUILT_DESIGN` (a design that the CLI rebuilds with
//! another shape than its saved bodies). Each test needs `PDM_LIVE_SOLIDCRAFT=1`, and its sample variable
//! set to a file; without them the test prints a skip line and passes.
//! `PDM_SOLIDCRAFT_CLI` names the CLI (default `solidcraft-cli`). `PDM_SPLIT_OUT` is a folder that
//! gets each report as JSON.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use pdm_agent_core::config::RebuiltBodies;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::split::dxf;
use pdm_agent_solidcraft::split::flow::{InstalledCli, PartReport, SplitError, SplitReport, split_design};
use serde_json::Value;

/// The `solidcraft-cli` program: `PDM_SOLIDCRAFT_CLI`, else `solidcraft-cli` on the path.
fn cli_program() -> PathBuf {
    std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"))
}

fn cli() -> InstalledCli {
    InstalledCli::new(cli_program())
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

fn holder() -> Holder {
    Holder {
        user: "designer".into(),
        host: "PC1".into(),
    }
}

/// A split's folder, server and design. A second split of the same design version runs on these.
struct Split {
    root: tempfile::TempDir,
    server: MemoryServer,
    design: ProjectPath,
    stem: String,
}

/// Write `report` as pretty JSON to `<PDM_SPLIT_OUT>/<stem><suffix>.json`, when `PDM_SPLIT_OUT` is set.
fn keep(stem: &str, suffix: &str, report: &SplitReport) {
    let Some(dir) = std::env::var_os("PDM_SPLIT_OUT") else {
        return;
    };
    let text = serde_json::to_string_pretty(report).unwrap();
    std::fs::write(PathBuf::from(dir).join(format!("{stem}{suffix}.json")), text).unwrap();
}

/// One split of the design of `s`, in a new workspace on the same folder.
fn split_in(s: &Split, suffix: &str) -> SplitReport {
    let mut ws = Workspace::open(s.root.path(), &s.server, holder()).unwrap();
    let report = split_design(&mut ws, &s.design, &cli()).unwrap();
    keep(&s.stem, suffix, &report);
    report
}

/// A new folder and server with `model` copied in as `Proj/Models/<file name>` and added. Nothing is split yet.
fn bed(model: &Path) -> Split {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let file = model.file_name().unwrap().to_string_lossy().into_owned();
    let design = ProjectPath::new(&format!("Proj/Models/{file}")).unwrap();
    {
        let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
        let local = ws.local_path(&design);
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::copy(model, &local).unwrap();
        ws.add(&design).unwrap();
    }
    let stem = model.file_stem().unwrap().to_string_lossy().into_owned();
    Split { root, server, design, stem }
}

/// Copy `model` into the PDM as `Proj/Models/<file name>`, add it, and split it.
fn split(model: &Path) -> (SplitReport, Split) {
    let s = bed(model);
    let report = split_in(&s, "");
    (report, s)
}

/// The part that holds the body `body`.
fn part_of<'a>(report: &'a SplitReport, body: &str) -> &'a PartReport {
    report
        .parts
        .iter()
        .find(|p| p.bodies.iter().any(|b| b == body))
        .unwrap_or_else(|| panic!("no part holds the body {body}: {report:?}"))
}

/// The layer names of the DXF of `part`, read from the workspace of `s`.
fn layers_of(s: &Split, part: &PartReport) -> BTreeSet<String> {
    let ws = Workspace::open(s.root.path(), &s.server, holder()).unwrap();
    let local = ws.local_path(&ProjectPath::new(&part.path).unwrap());
    let text = std::fs::read_to_string(&local).unwrap_or_else(|e| panic!("cannot read {}: {e}", local.display()));
    let parsed = dxf::parse(&text).unwrap();
    let layers: BTreeSet<String> = parsed.primitives.iter().map(|p| p.layer()).collect();
    layers
}

fn print_parts(report: &SplitReport) {
    for p in &report.parts {
        eprintln!(
            "part {} count {} thickness {} size {:?} bodies {:?}",
            p.name, p.count, p.thickness_mm, p.size_mm, p.bodies
        );
    }
}

/// The bodies of a part, sorted.
fn sorted_bodies(part: &PartReport) -> Vec<String> {
    let mut bodies = part.bodies.clone();
    bodies.sort();
    bodies
}

const NOPANEL: &str = r#"{"commands":[
 {"command":"solid.box","params":{"length":600,"width":400,"height":19,"corner":[0,0,0],"body_name":"Panel","operation":"new"}},
 {"command":"solid.cylinder","params":{"diameter":50,"height":100,"base":[1000,0,0],"body_name":"Post","operation":"new"}}
]}"#;

#[test]
fn live_shelves_turned_and_mirrored() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SPLIT_BODIES_1", "a SolidCraft design with several bodies, the first split sample") else { return };
    let (report, s) = split(&design);
    print_parts(&report);

    let shelf = part_of(&report, "Shelf");
    assert_eq!(sorted_bodies(shelf), vec!["Body1", "Body2", "Shelf"], "{shelf:?}");
    assert_eq!(shelf.count, 3, "{shelf:?}");

    let ell = part_of(&report, "Ell");
    let ell2 = part_of(&report, "Ell (2)");
    assert_ne!(ell.name, ell2.name, "Ell and Ell (2) are in one part");
    let mirrored = ell.mirror_of.as_deref() == Some(ell2.name.as_str()) || ell2.mirror_of.as_deref() == Some(ell.name.as_str());
    assert!(mirrored, "neither Ell part names the other as its mirror: {ell:?} {ell2:?}");

    let pocketed = part_of(&report, "Pocketed");
    let layers = layers_of(&s, pocketed);
    assert!(layers.contains("DEPTH_6.35"), "no DEPTH_6.35 layer: {layers:?}");
    assert!(!layers.iter().any(|l| l.starts_with("POCKET_")), "a POCKET_ layer: {layers:?}");
}

#[test]
fn live_turned_panels_group_and_holes_go_through() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SPLIT_BODIES_2", "a SolidCraft design with several bodies, the second split sample") else { return };
    let (report, s) = split(&design);
    print_parts(&report);

    assert_eq!(part_of(&report, "Angled").name, part_of(&report, "Tilted").name, "Angled and Tilted are not in one part");
    assert_eq!(part_of(&report, "Door").name, part_of(&report, "Door (2)").name, "Door and Door (2) are not in one part");

    let holed = part_of(&report, "Holed");
    let layers = layers_of(&s, holed);
    assert!(layers.contains("THROUGH"), "no THROUGH layer: {layers:?}");
    assert!(!layers.contains("CUT"), "a CUT layer: {layers:?}");
}

#[test]
fn live_pockets_from_either_face() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SPLIT_BODIES_3", "a SolidCraft design with several bodies, the third split sample") else { return };
    let (report, s) = split(&design);
    print_parts(&report);

    let top = part_of(&report, "TopPocket");
    assert_eq!(top.name, part_of(&report, "BottomPocket").name, "TopPocket and BottomPocket are not in one part");
    let layers = layers_of(&s, top);
    assert!(layers.contains("DEPTH_6.35"), "no DEPTH_6.35 layer: {layers:?}");

    let both = report.bodies.iter().find(|b| b.name == "BothPockets").unwrap();
    assert_eq!(both.state, "refused", "{both:?}");
    assert!(both.reason.as_deref().unwrap_or_default().contains("both faces"), "{both:?}");
}

#[test]
fn live_a_round_part_and_its_mirror() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SPLIT_BODIES_4", "a SolidCraft design with several bodies, the fourth split sample") else { return };
    let (report, _s) = split(&design);
    print_parts(&report);

    let round = part_of(&report, "Round");
    assert_eq!(round.name, part_of(&report, "Round (2)").name, "Round and Round (2) are not in one part");
    let third = part_of(&report, "Round (3)");
    assert_ne!(third.name, round.name, "Round (3) is in the Round part");
    assert!(third.mirror_of.is_some(), "Round (3) has no mirror_of: {third:?}");
}

#[test]
fn live_a_body_that_is_not_a_panel_is_refused() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let script = scratch.path().join("nopanel.json");
    std::fs::write(&script, NOPANEL).unwrap();
    let save = scratch.path().join("nopanel.sc");
    let status = std::process::Command::new(cli_program())
        .arg("run")
        .arg(&script)
        .arg("--save")
        .arg(&save)
        .arg("--quiet")
        .status()
        .unwrap();
    assert!(status.success(), "the script run failed: {status}");

    let (report, _s) = split(&save);
    print_parts(&report);
    let post = report.bodies.iter().find(|b| b.name == "Post").unwrap();
    assert_eq!(post.state, "refused", "{post:?}");
    assert!(!post.reason.as_deref().unwrap_or_default().is_empty(), "no reason: {post:?}");
    assert_eq!(part_of(&report, "Panel").count, 1);
}

#[test]
fn live_the_inch_design_splits_into_the_mapped_parts() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SC_INCH_DESIGN", "a multi-body SolidCraft design in inches") else { return };
    let Some(map_path) = sample("PDM_TEST_SC_INCH_PARTS_MAP", "the parts map (JSON) of that inch design") else { return };
    let map: Value = serde_json::from_str(&std::fs::read_to_string(&map_path).unwrap()).unwrap();

    let (report, s) = split(&design);
    print_parts(&report);
    assert_eq!(report.parts.len(), 8, "parts: {:?}", report.parts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>());
    for body in &report.bodies {
        assert_eq!(body.state, "part", "{body:?}");
    }

    for nest in map["nests"].as_array().unwrap() {
        let thickness = nest["thickness_mm"].as_f64().unwrap();
        for entry in nest["parts"].as_array().unwrap() {
            let mut want: Vec<String> = entry["bodies"].as_array().unwrap().iter().map(|b| b.as_str().unwrap().to_string()).collect();
            want.sort();
            let qty = usize::try_from(entry["qty"].as_u64().unwrap()).unwrap();
            let flat: Vec<f64> = entry["flat_size_mm"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
            let matches: Vec<&PartReport> = report.parts.iter().filter(|p| sorted_bodies(p) == want).collect();
            assert_eq!(matches.len(), 1, "{} {want:?}: {} parts hold these bodies", entry["part"], matches.len());
            let part = matches[0];
            assert_eq!(part.count, qty, "{part:?}");
            assert!((part.thickness_mm - thickness).abs() <= 0.01, "{part:?} against {thickness}");
            let near = |x: f64, y: f64| (x - y).abs() <= 0.01;
            let (w, h) = (part.size_mm[0], part.size_mm[1]);
            let same_size = (near(w, flat[0]) && near(h, flat[1])) || (near(w, flat[1]) && near(h, flat[0]));
            assert!(same_size, "{part:?} against {flat:?}");
        }
    }

    let again = split_in(&s, "-rerun");
    assert_eq!(again.parts.len(), report.parts.len());
    for part in &again.parts {
        let first = report.parts.iter().find(|p| p.name == part.name).unwrap_or_else(|| panic!("no first part named {}", part.name));
        assert_eq!(part.state, "unchanged", "{part:?}");
        assert_eq!(part.version, first.version, "{part:?}");
    }
}

/// A design that SolidCraft rebuilds with another shape than the bodies saved in it. The split with the
/// default `warn` setting goes on and names the rebuilt bodies. With `refuse` it makes no parts. Only with
/// `PDM_LIVE_SOLIDCRAFT=1`, and with `PDM_TEST_SC_REBUILT_DESIGN` naming that design.
#[test]
fn live_a_rebuilt_design_names_its_changed_bodies() {
    if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
        eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
        return;
    }
    let Some(design) = sample("PDM_TEST_SC_REBUILT_DESIGN", "a SolidCraft design that the installed solidcraft-cli rebuilds with another shape") else { return };

    let (report, _s) = split(&design);
    print_parts(&report);
    assert!(!report.rebuilt_differently.is_empty(), "no rebuilt lines: {report:?}");
    let note = report.rebuilt_note.clone().unwrap_or_default();
    eprintln!("note: {note}");
    assert!(note.contains("The split used the rebuilt bodies."), "{note}");

    let refused = bed(&design);
    let mut ws = Workspace::open(refused.root.path(), &refused.server, holder()).unwrap();
    let result = split_design(&mut ws, &refused.design, &cli().with_rebuilt_bodies(RebuiltBodies::Refuse));
    match result {
        Err(SplitError::Rebuilt(note)) => {
            eprintln!("refused: {note}");
            assert!(note.contains("made no parts"), "{note}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let prefix = format!("Proj/Parts/{}/", refused.stem);
    let parts: Vec<String> = refused
        .server
        .items()
        .unwrap()
        .into_iter()
        .map(|i| i.path.as_str().to_string())
        .filter(|p| p.starts_with(&prefix))
        .collect();
    assert!(parts.is_empty(), "the server has parts under {prefix}: {parts:?}");
}
