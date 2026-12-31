//! The model split flow (`split::flow`) on the fixture bodies, with a stand-in for
//! `solidcraft-cli`. The stand-in answers each command from the fixtures in `tests/fixtures/split`.
//! The server is the in-memory one.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use pdm_agent_core::config::RebuiltBodies;
use pdm_agent_core::hash;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{BomType, Holder, Link, LinkKind, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::rebuilt;
use pdm_agent_solidcraft::split::dxf::{self, Primitive};
use pdm_agent_solidcraft::split::flow::{SplitCli, SplitError, SplitReport, quantize, split_design};
use pdm_agent_solidcraft::split::straighten::straighten;
use serde_json::{Value, json};

/// One body of the stand-in design.
struct Body {
    name: String,
    /// The thickness in mm, and the faces: a faces fixture name, or the faces JSON text.
    measure: Result<(f64, String), String>,
    /// The flat fixture name.
    flat: Result<String, String>,
}

/// The stand-in `solidcraft-cli`: it answers from the bodies it was given.
struct StandIn {
    bodies: Vec<Body>,
    /// The body and the face each `sheet.recognize` was given.
    faces_passed: RefCell<Vec<(String, Option<String>)>>,
    /// The design path that each run got.
    designs_seen: RefCell<Vec<PathBuf>>,
    /// What the list run (`inspect.measure`) reports as rebuilt differently.
    rebuilt_list: Vec<String>,
    /// The connector setting that the stand-in gives.
    setting: RebuiltBodies,
}

impl StandIn {
    fn new(bodies: Vec<Body>) -> Self {
        Self {
            bodies,
            faces_passed: RefCell::new(Vec::new()),
            designs_seen: RefCell::new(Vec::new()),
            rebuilt_list: Vec::new(),
            setting: RebuiltBodies::Warn,
        }
    }

    /// The stand-in with these lines for its list run, and this connector setting.
    fn with_rebuilt(mut self, lines: &[&str], setting: RebuiltBodies) -> Self {
        self.rebuilt_list = lines.iter().map(|line| line.to_string()).collect();
        self.setting = setting;
        self
    }

    fn body_named(&self, name: &str) -> Result<&Body, String> {
        self.bodies
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("no body named {name}"))
    }
}

fn param_body(commands: &[Value]) -> &str {
    commands[0]["params"]["body"].as_str().unwrap_or_default()
}

impl SplitCli for StandIn {
    fn run_rebuilt(&self, design: &Path, commands: &[Value], work: &Path) -> Result<(Vec<Value>, Vec<String>), String> {
        let list = if commands[0]["command"].as_str() == Some("inspect.measure") {
            self.rebuilt_list.clone()
        } else {
            Vec::new()
        };
        self.run(design, commands, work).map(|results| (results, list))
    }

    fn rebuilt_bodies(&self) -> RebuiltBodies {
        self.setting
    }

    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String> {
        self.designs_seen.borrow_mut().push(design.to_path_buf());
        let command = commands[0]["command"].as_str().unwrap_or_default();
        match command {
            "inspect.measure" => {
                let bodies: Vec<Value> = self.bodies.iter().map(|b| json!({"name": b.name})).collect();
                Ok(vec![json!({"bodies": bodies})])
            }
            "sheet.measure_body" => {
                let body = self.body_named(param_body(commands))?;
                let (thickness, faces) = body.measure.clone()?;
                Ok(vec![json!({"thickness_mm": thickness}), json!({"faces": faces_of(&faces)})])
            }
            "sheet.recognize" => {
                let name = param_body(commands).to_string();
                let face = commands[0]["params"]["face"].as_str().map(str::to_string);
                let body = self.body_named(&name)?;
                self.faces_passed.borrow_mut().push((name.clone(), face));
                let flat = body.flat.clone()?;
                let dest = commands[2]["params"]["path"].as_str().unwrap_or_default();
                std::fs::copy(fixture(&format!("flat-{flat}.dxf")), dest).map_err(|e| e.to_string())?;
                Ok(vec![json!({}), json!({}), json!({})])
            }
            other => Err(format!("the stand-in has no answer for {other} in {}", work.display())),
        }
    }
}

fn fixture(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split").join(file)
}

/// The faces JSON of a fixture name, or of the JSON text given instead (a text starts with `{`).
fn faces_json(name: &str) -> Value {
    let text = if name.starts_with('{') {
        name.to_string()
    } else {
        std::fs::read_to_string(fixture(&format!("faces-{name}.json"))).unwrap()
    };
    serde_json::from_str(&text).unwrap()
}

fn faces_of(name: &str) -> Value {
    faces_json(name)["faces"].clone()
}

/// A body whose measure and flat come from one fixture.
fn body(name: &str, fixture_name: &str) -> Body {
    let thickness = faces_json(fixture_name)["thickness_mm"].as_f64().unwrap();
    Body {
        name: name.to_string(),
        measure: Ok((thickness, fixture_name.to_string())),
        flat: Ok(fixture_name.to_string()),
    }
}

fn holder() -> Holder {
    Holder {
        user: "designer".into(),
        host: "PC1".into(),
    }
}

fn p(text: &str) -> ProjectPath {
    ProjectPath::new(text).unwrap()
}

fn s(text: &str) -> String {
    text.to_string()
}

/// Put the design `Proj/Designs/Stand.sc` in the PDM with these bytes.
fn add_design(ws: &mut Workspace<'_>, bytes: &[u8]) -> ProjectPath {
    let design = p("Proj/Designs/Stand.sc");
    let local = ws.local_path(&design);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, bytes).unwrap();
    ws.add(&design).unwrap();
    design
}

fn run_split(ws: &mut Workspace<'_>, design: &ProjectPath, cli: &StandIn) -> SplitReport {
    split_design(ws, design, cli).unwrap()
}

fn has_layer(dxf_text: &str, layer: &str) -> bool {
    dxf_text.lines().any(|line| line.trim() == layer)
}

fn nudge(v: &mut Value) {
    if v.is_f64() {
        let x = v.as_f64().unwrap_or_default();
        *v = json!(x + 1e-9);
        return;
    }
    match v {
        Value::Array(items) => items.iter_mut().for_each(nudge),
        Value::Object(map) => map.values_mut().for_each(nudge),
        _ => {}
    }
}

#[test]
fn the_body_list_keeps_the_cli_order() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]);
    let report = run_split(&mut ws, &design, &cli);
    let got: Vec<(&str, &str)> = report.bodies.iter().map(|b| (b.name.as_str(), b.state.as_str())).collect();
    assert_eq!(got, vec![("Shelf", "part"), ("Small", "part")]);
}

#[test]
fn a_design_not_in_the_pdm_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let cli = StandIn::new(vec![body("Shelf", "shelf")]);
    let err = split_design(&mut ws, &p("Proj/Designs/Missing.sc"), &cli).unwrap_err();
    assert!(matches!(err, SplitError::NotInPdm(_)), "got {err:?}");
    assert!(err.to_string().contains("Check the design in first"), "got {err}");
}

#[test]
fn a_body_that_is_not_a_panel_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let one_face = r#"{"thickness_mm": 19.0, "faces": [{"name": "F1:+z", "area": 1000.0, "centroid": [0.0, 0.0, 19.0], "plane_normal": [0.0, 0.0, 1.0]}]}"#;
    let cli = StandIn::new(vec![Body {
        name: s("Planar"),
        measure: Ok((19.0, s(one_face))),
        flat: Ok(s("shelf")),
    }]);
    let report = run_split(&mut ws, &design, &cli);
    let body = &report.bodies[0];
    assert_eq!(body.state, "refused");
    assert_eq!(
        body.reason.as_deref(),
        Some("not a flat panel: no two opposite faces are the thickness apart")
    );
    assert!(report.parts.is_empty());
}

#[test]
fn pockets_on_both_faces_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("BothPockets", "both_pockets")]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.bodies[0].state, "refused");
    assert_eq!(
        report.bodies[0].reason.as_deref(),
        Some("pockets open from both faces: it needs two setups")
    );
    assert!(report.parts.is_empty());
}

#[test]
fn one_failed_body_does_not_stop_the_others() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![
        Body {
            name: s("Broken"),
            measure: Err(s("boom")),
            flat: Ok(s("shelf")),
        },
        body("Small", "small"),
    ]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.bodies[0].state, "refused");
    assert_eq!(report.bodies[0].reason.as_deref(), Some("boom"));
    assert_eq!(report.bodies[1].state, "part");
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].name, "Small");
}

#[test]
fn a_pocket_and_a_through_hole_get_router_layers() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![
        body("TopPocket", "top_pocket"),
        body("Holed", "holed"),
        body("Shelf", "shelf"),
    ]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 3);

    assert_eq!(
        *cli.faces_passed.borrow(),
        vec![
            (s("TopPocket"), Some(s("F1:+z"))),
            (s("Holed"), None),
            (s("Shelf"), None),
        ]
    );

    let pocket = std::fs::read_to_string(ws.local_path(&p("Proj/Parts/Stand/TopPocket.dxf"))).unwrap();
    assert!(has_layer(&pocket, "DEPTH_6.35"), "no DEPTH_6.35 layer");
    assert!(!has_layer(&pocket, "CUT"));
    assert!(!pocket.contains("POCKET_"));

    let holed = std::fs::read_to_string(ws.local_path(&p("Proj/Parts/Stand/Holed.dxf"))).unwrap();
    assert!(has_layer(&holed, "THROUGH"), "no THROUGH layer");
    assert!(!has_layer(&holed, "CUT"));
}

#[test]
fn turned_shelves_are_one_part() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![
        body("Shelf", "shelf"),
        body("Body1", "shelf_copy"),
        body("Body2", "shelf_turned90"),
    ]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].count, 3);
    assert_eq!(report.parts[0].bodies, vec![s("Shelf"), s("Body1"), s("Body2")]);
}

#[test]
fn a_panel_turned_30_degrees_groups_with_its_twin() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf"), body("Angled", "angled30")]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].count, 2);
}

#[test]
fn a_mirror_pair_is_two_parts_with_a_note() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Ell", "ell"), body("Ell (2)", "ell_mirror")]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert_eq!(report.parts[0].name, "Ell");
    assert_eq!(report.parts[0].mirror_of, None);
    assert_eq!(report.parts[1].name, "Ell (2)");
    assert_eq!(report.parts[1].mirror_of, Some(s("Ell")));
}

#[test]
fn a_rectangle_is_not_its_own_mirror() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert!(report.parts.iter().all(|part| part.mirror_of.is_none()));
}

#[test]
fn names_use_the_common_word_prefix() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Side L", "shelf"), body("Side R", "shelf")]);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].name, "Side");
    assert_eq!(report.parts[0].path, "Proj/Parts/Stand/Side.dxf");
    assert!(ws.local_path(&p("Proj/Parts/Stand/Side.dxf")).is_file());
}

#[test]
fn the_part_item_links_the_design_version_and_has_its_properties() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let design_item = ws.server().find(&design).unwrap().unwrap();
    let cli = StandIn::new(vec![body("Shelf", "shelf")]);
    run_split(&mut ws, &design, &cli);

    let part_path = p("Proj/Parts/Stand/Shelf.dxf");
    let part = ws.server().find(&part_path).unwrap().unwrap();
    let versions = ws.server().versions(&part.id).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(
        versions[0].links,
        vec![Link {
            item: design_item.id.clone(),
            version: design_item.current.id.clone(),
            kind: LinkKind::Model,
            bom_type: BomType::Normal,
        }]
    );

    let props = ws.server().properties(&part.id).unwrap();
    assert_eq!(props.len(), 7, "properties: {props:?}");
    assert_eq!(props["split.thickness_mm"], json!(19.0));
    assert_eq!(props["split.count"], json!(1));
    assert_eq!(props["split.source_path"], json!("Proj/Designs/Stand.sc"));
    assert_eq!(props["split.source_version"], json!(1));
    assert_eq!(props["split.bodies"], json!(["Shelf"]));
    let dxf_bytes = std::fs::read(ws.local_path(&part_path)).unwrap();
    assert_eq!(props["split.part_key"], json!(hash::sha256_bytes(&dxf_bytes)));
    assert_eq!(props["split.mirror_of"], json!(""));
}

#[test]
fn a_rerun_makes_no_new_versions() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let first = run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]));
    let second = run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]));
    assert_eq!(second.parts.len(), 2);
    for (a, b) in first.parts.iter().zip(&second.parts) {
        assert_eq!(b.state, "unchanged", "{}", b.name);
        assert_eq!(a.version, b.version);
        let item = b.item.clone().unwrap();
        assert_eq!(ws.server().versions(&item).unwrap().len(), 1);
    }
}

#[test]
fn one_changed_part_gets_a_new_version() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design v1");
    run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]));

    // A new version of the design: Small is now thicker.
    let design_item = ws.server().find(&design).unwrap().unwrap();
    ws.server().check_out(&design_item.id, &holder()).unwrap();
    ws.server()
        .check_in(&design_item.id, &design_item.current.id, b"design v2", &holder(), &[], false)
        .unwrap();
    let cli = StandIn::new(vec![body("Shelf", "shelf"), body("Small", "thick")]);
    let report = run_split(&mut ws, &design, &cli);

    let small = report.parts.iter().find(|p| p.name == "Small").unwrap();
    assert_eq!(small.state, "new_version");
    assert_eq!(small.version, Some(2));
    let shelf = report.parts.iter().find(|p| p.name == "Shelf").unwrap();
    assert_eq!(shelf.state, "unchanged");
    assert_eq!(shelf.version, Some(1));
    let shelf_item = shelf.item.clone().unwrap();
    let props = ws.server().properties(&shelf_item).unwrap();
    assert_eq!(props["split.source_version"], json!(2));
}

#[test]
fn a_part_the_new_version_no_longer_has_is_reported() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]));
    let report = run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf")]));
    assert_eq!(report.gone, vec![s("Proj/Parts/Stand/Small.dxf")]);
    assert!(ws.server().find(&p("Proj/Parts/Stand/Small.dxf")).unwrap().is_some());
}

#[test]
fn the_working_copy_is_compared() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf")]);
    assert_eq!(run_split(&mut ws, &design, &cli).working_copy, "same");

    ws.check_out(&design).unwrap();
    std::fs::write(ws.local_path(&design), b"edited here").unwrap();
    assert_eq!(run_split(&mut ws, &design, &cli).working_copy, "differs");
}

#[test]
fn the_pin_is_read_not_the_working_copy() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf"), body("Small", "small")]);
    run_split(&mut ws, &design, &cli);

    let pin_suffix = Path::new(".pdm-agent").join("split").join("pin").join("Stand.sc");
    let seen = cli.designs_seen.borrow();
    assert!(!seen.is_empty(), "the stand-in was never run");
    for path in seen.iter() {
        assert!(path.ends_with(&pin_suffix), "run read {}", path.display());
    }
}

#[test]
fn quantize_removes_float_noise() {
    let text = std::fs::read_to_string(fixture("flat-shelf.dxf")).unwrap();
    let prims = dxf::parse(&text).unwrap().primitives;
    let mut value = serde_json::to_value(&prims).unwrap();
    nudge(&mut value);
    let noisy: Vec<Primitive> = serde_json::from_value(value).unwrap();
    assert_ne!(prims, noisy);
    let clean = dxf::write(&quantize(&straighten(&prims)), None, "STOCK");
    let noisy_out = dxf::write(&quantize(&straighten(&noisy)), None, "STOCK");
    assert_eq!(clean, noisy_out);
}

const BODY_LINE: &str = "Shelf came out differently when this version of SolidCraft rebuilt the design (its corner at (2.356, 104.136, 0.000) moved or is gone; volume 141.372 mm³ saved, 141.372 mm³ rebuilt): the rebuilt body is used";
const SKETCH_LINE: &str = "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";

#[test]
fn a_changed_body_is_warned_and_the_split_goes_on() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf")]).with_rebuilt(&[BODY_LINE], RebuiltBodies::Warn);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].state, "added");
    assert_eq!(report.rebuilt_differently, vec![s(BODY_LINE)]);
    let note = report.rebuilt_note.clone().unwrap();
    assert!(note.contains("The split used the rebuilt bodies."), "{note}");
    assert!(note.contains(rebuilt::WHAT_TO_DO), "{note}");
}

#[test]
fn a_changed_body_is_refused_with_the_refuse_setting() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Shelf", "shelf")]).with_rebuilt(&[BODY_LINE], RebuiltBodies::Refuse);
    let err = split_design(&mut ws, &design, &cli).unwrap_err();
    let SplitError::Rebuilt(note) = &err else {
        panic!("got {err:?}");
    };
    assert!(note.contains("made no parts"), "{note}");
    assert!(err.to_string().contains(rebuilt::WHAT_TO_DO), "{err}");
    assert!(ws.server().find(&p("Proj/Parts/Stand/Shelf.dxf")).unwrap().is_none());
    assert_eq!(cli.designs_seen.borrow().len(), 1, "only the list run was asked");
}

#[test]
fn a_changed_sketch_alone_does_not_stop_the_refuse_setting() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, br#"{"features":[{"type":"sketch","name":"Loose"}]}"#);
    let cli = StandIn::new(vec![body("Shelf", "shelf")]).with_rebuilt(&[SKETCH_LINE], RebuiltBodies::Refuse);
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.rebuilt_differently, vec![s(SKETCH_LINE)]);
    let note = report.rebuilt_note.clone().unwrap();
    assert!(note.contains("No body changed"), "{note}");
}

#[test]
fn no_list_means_no_rebuilt_fields() {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let report = run_split(&mut ws, &design, &StandIn::new(vec![body("Shelf", "shelf")]));
    assert!(report.rebuilt_differently.is_empty());
    assert!(report.rebuilt_note.is_none());
    let value = serde_json::to_value(&report).unwrap();
    assert!(value.get("rebuilt_differently").is_none());
    assert!(value.get("rebuilt_note").is_none());
}
