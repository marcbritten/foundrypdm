//! The model split flow (`split::flow`) on the fixture bodies, with a stand-in for
//! `solidcraft-cli`. The stand-in answers each command from the fixtures in `tests/fixtures/split`.
//! The server is the in-memory one.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use pdm_agent_core::hash;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, Link, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::split::dxf::{self, Primitive};
use pdm_agent_solidcraft::split::flow::{SplitCli, SplitError, SplitReport, quantize, split_design};
use pdm_agent_solidcraft::split::straighten::straighten;
use serde_json::{Value, json};

/// One body of the stand-in design.
struct Body {
    name: String,
    /// The definition: the name that the sheet commands take. It is the body name for a body that
    /// is not a placed copy.
    definition: String,
    material: String,
    /// The thickness in mm, and the faces: a faces fixture name, or the faces JSON text.
    measure: Result<(f64, String), String>,
    /// The flat fixture name.
    flat: Result<String, String>,
}

/// The component answers of the stand-in: the components of `component.list`, one
/// `component.metadata` answer for each non-root component, and the rows of `assembly.bom`.
#[derive(Clone, Default)]
struct Components {
    list: Vec<Value>,
    metadata: Vec<Value>,
    rows: Vec<Value>,
}

/// The stand-in `solidcraft-cli`: it answers from the bodies it was given. A run stops at the
/// first command that fails, as the real CLI does.
struct StandIn {
    bodies: Vec<Body>,
    /// None: the design has no components. `component.list` then gives the root only.
    components: Option<Components>,
    /// A command name that fails in every run.
    failing: Option<String>,
    /// The body and the face each `sheet.recognize` was given.
    faces_passed: RefCell<Vec<(String, Option<String>)>>,
    /// The body name that each sheet or model command was given.
    bodies_sent: RefCell<Vec<String>>,
    /// The design path that each run got.
    designs_seen: RefCell<Vec<PathBuf>>,
}

impl StandIn {
    fn new(bodies: Vec<Body>) -> Self {
        Self {
            bodies,
            components: None,
            failing: None,
            faces_passed: RefCell::new(Vec::new()),
            bodies_sent: RefCell::new(Vec::new()),
            designs_seen: RefCell::new(Vec::new()),
        }
    }

    /// The same stand-in with these component answers.
    fn with_components(mut self, components: Components) -> Self {
        self.components = Some(components);
        self
    }

    /// The same stand-in, where the command `command` always fails.
    fn failing_on(mut self, command: &str) -> Self {
        self.failing = Some(command.to_string());
        self
    }

    /// The body with this bare name, for a sheet command. A placed copy is refused, as the CLI
    /// refuses it.
    fn sheet_body(&self, name: &str) -> Result<&Body, String> {
        let body = self
            .bodies
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("no body named {name}"))?;
        if body.definition != body.name {
            return Err(format!("`{name}` is not a sheet metal body"));
        }
        Ok(body)
    }

    /// The answer to one command.
    fn answer(&self, command: &Value, work: &Path) -> Result<Value, String> {
        let name = command["command"].as_str().unwrap_or_default();
        let params = &command["params"];
        if self.failing.as_deref() == Some(name) {
            return Err(format!("the stand-in fails {name}"));
        }
        match name {
            "inspect.measure" if params["names_only"].as_bool() == Some(true) => {
                let bodies: Vec<Value> = self
                    .bodies
                    .iter()
                    .map(|b| json!({"name": b.name, "definition": b.definition}))
                    .collect();
                Ok(json!({"bodies": bodies}))
            }
            "inspect.measure" => {
                let bodies: Vec<Value> = self
                    .bodies
                    .iter()
                    .map(|b| json!({"name": b.name, "material": b.material}))
                    .collect();
                Ok(json!({"bodies": bodies, "body_count": bodies.len()}))
            }
            "component.list" => {
                let components = match &self.components {
                    Some(c) => c.list.clone(),
                    None => vec![root_component(&[])],
                };
                Ok(json!({"active": 0, "active_path": [], "components": components, "pending_moves": []}))
            }
            "component.metadata" => {
                let id = params["component"].as_i64().unwrap_or(-1);
                self.components
                    .as_ref()
                    .and_then(|c| c.metadata.iter().find(|m| m["component"].as_i64() == Some(id)).cloned())
                    .ok_or_else(|| format!("no component {id}"))
            }
            "assembly.bom" => {
                let Some(components) = &self.components else {
                    return Ok(json!({"component": 0, "group_by": ["definition"], "rows": []}));
                };
                // Each row names the component it counts, as the CLI does.
                let rows: Vec<Value> = components
                    .rows
                    .iter()
                    .map(|row| {
                        let mut row = row.clone();
                        let id = row["components"][0].as_i64().unwrap_or(-1);
                        let name = components
                            .list
                            .iter()
                            .find(|c| c["id"].as_i64() == Some(id))
                            .and_then(|c| c["name"].as_str())
                            .unwrap_or_default();
                        row["definition"] = json!(name);
                        row
                    })
                    .collect();
                Ok(json!({"component": 0, "group_by": ["definition"], "rows": rows}))
            }
            "sheet.measure_body" => {
                let body = self.sheet_body(self.note_body(params))?;
                let (thickness, _) = body.measure.clone()?;
                Ok(json!({"thickness_mm": thickness}))
            }
            "model.faces" => {
                let body = self.sheet_body(self.note_body(params))?;
                let (_, faces) = body.measure.clone()?;
                Ok(json!({"faces": faces_of(&faces)}))
            }
            "sheet.recognize" => {
                let body_name = self.note_body(params).to_string();
                let face = params["face"].as_str().map(str::to_string);
                let body = self.sheet_body(&body_name)?;
                body.flat.clone()?;
                self.faces_passed.borrow_mut().push((body_name, face));
                Ok(json!({}))
            }
            "sheet.flat_pattern" => {
                self.sheet_body(self.note_body(params))?;
                Ok(json!({}))
            }
            "sheet.export_dxf" => {
                let body = self.sheet_body(self.note_body(params))?;
                let flat = body.flat.clone()?;
                let dest = params["path"].as_str().unwrap_or_default();
                std::fs::copy(fixture(&format!("flat-{flat}.dxf")), dest).map_err(|e| e.to_string())?;
                Ok(json!({}))
            }
            other => Err(format!("the stand-in has no answer for {other} in {}", work.display())),
        }
    }

    /// The body name of a sheet command, recorded for the tests.
    fn note_body<'a>(&self, params: &'a Value) -> &'a str {
        let name = params["body"].as_str().unwrap_or_default();
        self.bodies_sent.borrow_mut().push(name.to_string());
        name
    }
}

/// The names of the placed copies that a sheet command was given. Must be empty.
fn placement_names_sent(cli: &StandIn) -> Vec<String> {
    cli.bodies_sent
        .borrow()
        .iter()
        .filter(|name| name.contains(" ("))
        .cloned()
        .collect()
}

impl SplitCli for StandIn {
    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String> {
        self.designs_seen.borrow_mut().push(design.to_path_buf());
        let mut answers = Vec::new();
        for command in commands {
            answers.push(self.answer(command, work)?);
        }
        Ok(answers)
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

/// A body whose measure and flat come from one fixture. It is not a placed copy.
fn body(name: &str, fixture_name: &str) -> Body {
    let thickness = faces_json(fixture_name)["thickness_mm"].as_f64().unwrap();
    Body {
        name: name.to_string(),
        definition: name.to_string(),
        material: "Default".to_string(),
        measure: Ok((thickness, fixture_name.to_string())),
        flat: Ok(fixture_name.to_string()),
    }
}

/// The same body with another material.
fn with_material(mut body: Body, material: &str) -> Body {
    body.material = material.to_string();
    body
}

/// A placed copy of the definition `definition`. The CLI refuses its body, so its measure and
/// flat are refused too.
fn placed(name: &str, definition: &str) -> Body {
    Body {
        name: name.to_string(),
        definition: definition.to_string(),
        material: "Default".to_string(),
        measure: Err(format!("`{name}` is not a sheet metal body")),
        flat: Err(format!("`{name}` is not a sheet metal body")),
    }
}

/// The root component with its bodies.
fn root_component(bodies: &[&str]) -> Value {
    json!({
        "bodies": bodies,
        "children": [],
        "construction": [],
        "features": [],
        "id": 0,
        "name": "Design",
        "occurrences": [],
        "parent": null,
        "sketches": []
    })
}

/// A component with its bodies and its occurrences.
fn component(id: i64, name: &str, parent: i64, bodies: &[&str], occurrences: Vec<Value>) -> Value {
    json!({
        "bodies": bodies,
        "construction": [],
        "features": [],
        "id": id,
        "name": name,
        "occurrences": occurrences,
        "parent": parent,
        "sketches": []
    })
}

/// One occurrence of a component, with its own bom type when it has one.
fn occurrence(id: i64, name: &str, component: i64, parent: i64, bom_type: Option<&str>) -> Value {
    let mut value = json!({
        "component": component,
        "grounded": false,
        "id": id,
        "name": name,
        "parent": parent,
        "transform": [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]
    });
    if let Some(bom_type) = bom_type {
        value["bom_type"] = json!(bom_type);
    }
    value
}

/// The `component.metadata` answer of a component.
fn metadata(component: i64, bom_type: &str, part_number: Option<&str>, material: Option<&str>) -> Value {
    json!({
        "bom_quantity": null,
        "bom_type": bom_type,
        "component": component,
        "description": null,
        "finish": null,
        "material": material,
        "metadata": {},
        "name": format!("C{component}"),
        "part_number": part_number,
        "properties": {},
        "revision": null,
        "virtual": false
    })
}

/// One row of `assembly.bom` grouped by definition. `quantity` is the total and its unit, when
/// the component has a bom quantity.
fn bom_row(bom_type: &str, component: i64, count: u64, quantity: Option<(f64, &str)>) -> Value {
    let mut row = json!({
        "bom_type": bom_type,
        "components": [component],
        "count": count,
        "description": "",
        "finish": "",
        "item": component,
        "material": "Default",
        "part_number": "",
        "properties": {},
        "revision": ""
    });
    if let Some((total, unit)) = quantity {
        row["quantity"] = json!(total);
        row["quantity_unit"] = json!(unit);
    }
    row
}

/// The components of a design: `list` holds the root and the other components.
fn design_components(list: Vec<Value>, metadata: Vec<Value>, rows: Vec<Value>) -> Components {
    Components { list, metadata, rows }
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

/// Run the split. Every test checks here that no two parts of the split have the same path.
fn run_split(ws: &mut Workspace<'_>, design: &ProjectPath, cli: &StandIn) -> SplitReport {
    let report = split_design(ws, design, cli).unwrap();
    let mut paths: Vec<String> = report.parts.iter().map(|p| p.path.to_lowercase()).collect();
    let count = paths.len();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), count, "two parts share a path");
    report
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
        definition: s("Planar"),
        material: s("Default"),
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
            definition: s("Broken"),
            material: s("Default"),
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
        }]
    );

    let props = ws.server().properties(&part.id).unwrap();
    assert_eq!(props.len(), 10, "properties: {props:?}");
    assert_eq!(props["split.part_number"], json!(""));
    assert_eq!(props["split.material"], json!("Default"));
    assert_eq!(props["split.components"], json!([]));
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

/// A fresh PDM with the design checked in, for one split.
fn split_setup() -> (tempfile::TempDir, MemoryServer) {
    (tempfile::tempdir().unwrap(), MemoryServer::new())
}

#[test]
fn two_placements_of_one_component_are_two_parts() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![
        body("P1", "shelf"),
        body("P2", "small"),
        placed("P1 (Pair:2)", "P1"),
        placed("P2 (Pair:2)", "P2"),
    ])
    .with_components(design_components(
        vec![
            root_component(&[]),
            component(
                1,
                "Pair",
                0,
                &["P1", "P2"],
                vec![occurrence(2, "Pair:1", 1, 0, None), occurrence(3, "Pair:2", 1, 0, None)],
            ),
        ],
        vec![metadata(1, "normal", None, None)],
        vec![bom_row("normal", 1, 2, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("P1", 2));
    assert_eq!((report.parts[1].name.as_str(), report.parts[1].count), ("P2", 2));
    assert!(report.bodies.iter().all(|b| b.state == "part"));
    assert!(placement_names_sent(&cli).is_empty());
}

#[test]
fn a_body_in_a_nested_component_counts_its_placements() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("LeafBody", "shelf"), placed("LeafBody (Sub:2/Leaf:1)", "LeafBody")])
        .with_components(design_components(
            vec![
                root_component(&[]),
                component(2, "Sub", 0, &[], vec![occurrence(4, "Sub:1", 2, 0, None), occurrence(5, "Sub:2", 2, 0, None)]),
                component(3, "Leaf", 2, &["LeafBody"], vec![occurrence(6, "Leaf:1", 3, 2, None)]),
            ],
            vec![metadata(2, "normal", None, None), metadata(3, "normal", None, None)],
            vec![bom_row("normal", 3, 2, None)],
        ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].name, "Leaf");
    assert_eq!(report.parts[0].count, 2);
    assert_eq!(report.bodies[1].state, "part");
    assert!(placement_names_sent(&cli).is_empty());
}

#[test]
fn purchased_and_reference_components_make_no_part() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Bought", "shelf"), body("Ref", "small")]).with_components(design_components(
        vec![
            root_component(&[]),
            component(1, "Bought", 0, &["Bought"], vec![occurrence(2, "Bought:1", 1, 0, None)]),
            component(3, "Ref", 0, &["Ref"], vec![occurrence(4, "Ref:1", 3, 0, None)]),
        ],
        vec![metadata(1, "purchased", None, None), metadata(3, "reference", None, None)],
        vec![bom_row("purchased", 1, 1, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert!(report.parts.is_empty());
    assert_eq!(report.bodies[0].state, "skipped");
    assert_eq!(report.bodies[0].reason.as_deref(), Some("purchased part"));
    assert_eq!(report.bodies[1].state, "skipped");
    assert_eq!(report.bodies[1].reason.as_deref(), Some("reference part"));
    assert!(cli.bodies_sent.borrow().iter().all(|n| n != "Bought" && n != "Ref"));
}

#[test]
fn a_purchased_occurrence_is_a_skipped_placement() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Normal", "shelf"), placed("Normal (Normal:2)", "Normal")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(
                    1,
                    "Normal",
                    0,
                    &["Normal"],
                    vec![occurrence(2, "Normal:1", 1, 0, None), occurrence(3, "Normal:2", 1, 0, Some("purchased"))],
                ),
            ],
            vec![metadata(1, "normal", None, None)],
            vec![bom_row("normal", 1, 1, None), bom_row("purchased", 1, 1, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Normal", 1));
    assert_eq!(report.bodies[1].state, "skipped");
    assert_eq!(report.bodies[1].reason.as_deref(), Some("purchased placement"));
    assert_eq!(report.bodies[1].part.as_deref(), Some("Normal"));
    assert!(placement_names_sent(&cli).is_empty());
}

#[test]
fn equal_shapes_with_part_numbers_are_two_parts() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("ShelfA", "shelf"), body("ShelfB", "shelf_copy")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(1, "ShelfA", 0, &["ShelfA"], vec![occurrence(2, "ShelfA:1", 1, 0, None)]),
                component(3, "ShelfB", 0, &["ShelfB"], vec![occurrence(4, "ShelfB:1", 3, 0, None)]),
            ],
            vec![metadata(1, "normal", Some("SH-1"), None), metadata(3, "normal", Some("SH-2"), None)],
            vec![bom_row("normal", 1, 1, None), bom_row("normal", 3, 1, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("SH-1", 1));
    assert_eq!((report.parts[1].name.as_str(), report.parts[1].count), ("SH-2", 1));
    assert_eq!(report.parts[0].part_number.as_deref(), Some("SH-1"));
}

#[test]
fn equal_shapes_with_different_materials_are_two_parts() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("ShelfA", "shelf"), with_material(body("ShelfB", "shelf_copy"), "Steel")])
        .with_components(design_components(
            vec![
                root_component(&[]),
                component(1, "ShelfA", 0, &["ShelfA"], vec![occurrence(2, "ShelfA:1", 1, 0, None)]),
                component(3, "ShelfB", 0, &["ShelfB"], vec![occurrence(4, "ShelfB:1", 3, 0, None)]),
            ],
            vec![metadata(1, "normal", None, None), metadata(3, "normal", None, None)],
            vec![bom_row("normal", 1, 1, None), bom_row("normal", 3, 1, None)],
        ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert_eq!(report.parts[0].material, "Default");
    assert_eq!(report.parts[1].material, "Steel");
}

#[test]
fn equal_shapes_with_equal_materials_are_one_part_of_two() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Side L", "shelf"), body("Side R", "shelf_copy")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(1, "Side L", 0, &["Side L"], vec![occurrence(2, "Side L:1", 1, 0, None)]),
                component(3, "Side R", 0, &["Side R"], vec![occurrence(4, "Side R:1", 3, 0, None)]),
            ],
            vec![metadata(1, "normal", None, None), metadata(3, "normal", None, None)],
            vec![bom_row("normal", 1, 1, None), bom_row("normal", 3, 1, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!(report.parts[0].count, 2);
    assert_eq!(report.parts[0].components, vec![s("Side L"), s("Side R")]);
}

#[test]
fn a_mirrored_instance_is_the_same_part() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Ell", "ell"), placed("Ell (Ell:2)", "Ell")]).with_components(design_components(
        vec![
            root_component(&[]),
            component(
                1,
                "Ell",
                0,
                &["Ell"],
                vec![occurrence(2, "Ell:1", 1, 0, None), occurrence(3, "Ell:2", 1, 0, None)],
            ),
        ],
        vec![metadata(1, "normal", None, None)],
        vec![bom_row("normal", 1, 2, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Ell", 2));
    assert_eq!(report.parts[0].mirror_of, None);
    assert!(placement_names_sent(&cli).is_empty());
}

#[test]
fn an_opposite_hand_copy_is_a_second_part_named_by_its_component() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Ell", "ell"), body("Ell (2)", "ell_mirror")]).with_components(design_components(
        vec![
            root_component(&[]),
            component(1, "Ell", 0, &["Ell"], vec![occurrence(2, "Ell:1", 1, 0, None)]),
            component(3, "Ell (mirror)", 0, &["Ell (2)"], vec![occurrence(4, "Ell (mirror):1", 3, 0, None)]),
        ],
        vec![metadata(1, "normal", None, None), metadata(3, "normal", None, None)],
        vec![bom_row("normal", 1, 1, None), bom_row("normal", 3, 1, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 2);
    assert_eq!(report.parts[0].name, "Ell");
    assert_eq!(report.parts[0].mirror_of, None);
    assert_eq!(report.parts[1].name, "Ell (mirror)");
    assert_eq!(report.parts[1].mirror_of, Some(s("Ell")));
}

#[test]
fn a_bom_quantity_gives_the_total_pieces() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Qty", "shelf"), placed("Qty (Qty:2)", "Qty")]).with_components(design_components(
        vec![
            root_component(&[]),
            component(
                1,
                "Qty",
                0,
                &["Qty"],
                vec![occurrence(2, "Qty:1", 1, 0, None), occurrence(3, "Qty:2", 1, 0, None)],
            ),
        ],
        vec![metadata(1, "normal", None, None)],
        vec![bom_row("normal", 1, 2, Some((8.0, "pieces")))],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Qty", 8));
    assert_eq!(
        report.parts[0].reason.as_deref(),
        Some("the count comes from the bill of materials")
    );
}

#[test]
fn a_deleted_first_placement_moves_the_bare_name() {
    // Del:1 was deleted. Its bare name moved to Del:2, and two placements remain.
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("DelBody", "shelf"), placed("DelBody (Del:3)", "DelBody")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(
                    1,
                    "Del",
                    0,
                    &["DelBody"],
                    vec![occurrence(2, "Del:2", 1, 0, None), occurrence(3, "Del:3", 1, 0, None)],
                ),
            ],
            vec![metadata(1, "normal", None, None)],
            vec![bom_row("normal", 1, 2, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Del", 2));
    assert_eq!(report.parts[0].bodies, vec![s("DelBody"), s("DelBody (Del:3)")]);
}

/// A design with the component "Pair" (two bodies, placed twice), and a failing run `command`.
fn pair_design_failing(command: &str) -> StandIn {
    StandIn::new(vec![
        body("P1", "shelf"),
        body("P2", "small"),
        placed("P1 (Pair:2)", "P1"),
        placed("P2 (Pair:2)", "P2"),
    ])
    .with_components(design_components(
        vec![
            root_component(&[]),
            component(
                1,
                "Pair",
                0,
                &["P1", "P2"],
                vec![occurrence(2, "Pair:1", 1, 0, None), occurrence(3, "Pair:2", 1, 0, None)],
            ),
        ],
        vec![metadata(1, "normal", None, None)],
        vec![bom_row("normal", 1, 2, None)],
    ))
    .failing_on(command)
}

/// Split the design of `cli`, and check that nothing was written: no part item, and only the
/// design is on the server. Returns the error.
fn split_that_must_fail(cli: &StandIn) -> SplitError {
    let root = tempfile::tempdir().unwrap();
    let server = MemoryServer::new();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let err = split_design(&mut ws, &design, cli).unwrap_err();
    assert_eq!(ws.server().items().unwrap().len(), 1, "only the design is on the server");
    assert!(ws.server().find(&p("Proj/Parts/Stand/P1.dxf")).unwrap().is_none());
    assert!(cli.bodies_sent.borrow().is_empty(), "a sheet command ran");
    err
}

#[test]
fn a_failed_parts_run_stops_the_split_and_writes_nothing() {
    let err = split_that_must_fail(&pair_design_failing("component.list"));
    assert!(matches!(err, SplitError::Components(_)), "{err:?}");
    assert!(err.to_string().contains("Nothing was written."));
}

#[test]
fn a_failed_meta_run_stops_the_split_and_writes_nothing() {
    let err = split_that_must_fail(&pair_design_failing("component.metadata"));
    assert!(matches!(err, SplitError::Components(_)), "{err:?}");
}

#[test]
fn a_component_with_a_purchased_first_placement_keeps_its_second() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Normal", "shelf"), placed("Normal (Normal:2)", "Normal")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(
                    1,
                    "Normal",
                    0,
                    &["Normal"],
                    vec![occurrence(2, "Normal:1", 1, 0, Some("purchased")), occurrence(3, "Normal:2", 1, 0, None)],
                ),
            ],
            vec![metadata(1, "normal", None, None)],
            vec![bom_row("normal", 1, 1, None), bom_row("purchased", 1, 1, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.bodies[0].state, "skipped");
    assert_eq!(report.bodies[0].reason.as_deref(), Some("purchased placement"));
    assert_eq!(report.bodies[1].state, "part");
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Normal", 1));
}

#[test]
fn a_subassembly_placed_twice_with_all_occurrences_purchased_makes_no_part() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("LeafBody", "shelf"), placed("LeafBody (Sub:2/Leaf:1)", "LeafBody")])
        .with_components(design_components(
            vec![
                root_component(&[]),
                component(
                    2,
                    "Sub",
                    0,
                    &[],
                    vec![
                        occurrence(4, "Sub:1", 2, 0, Some("purchased")),
                        occurrence(5, "Sub:2", 2, 0, Some("purchased")),
                    ],
                ),
                component(3, "Leaf", 2, &["LeafBody"], vec![occurrence(6, "Leaf:1", 3, 2, None)]),
            ],
            vec![metadata(2, "normal", None, None), metadata(3, "normal", None, None)],
            vec![bom_row("purchased", 2, 2, None)],
        ));
    let report = run_split(&mut ws, &design, &cli);
    assert!(report.parts.is_empty());
    assert_eq!(report.bodies[0].reason.as_deref(), Some("purchased placement"));
    assert_eq!(report.bodies[1].reason.as_deref(), Some("purchased placement"));
    assert!(report.bodies.iter().all(|b| b.state == "skipped"));
    assert!(cli.bodies_sent.borrow().iter().all(|n| n != "LeafBody"));
}

#[test]
fn a_mirrored_component_with_a_reference_placement_skips_that_placement() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![
        body("Ell", "ell"),
        body("Ell (2)", "ell_mirror"),
        placed("Ell (2) (Ell (mirror):2)", "Ell (2)"),
    ])
    .with_components(design_components(
        vec![
            root_component(&[]),
            component(1, "Ell", 0, &["Ell"], vec![occurrence(2, "Ell:1", 1, 0, None)]),
            component(
                3,
                "Ell (mirror)",
                0,
                &["Ell (2)"],
                vec![
                    occurrence(4, "Ell (mirror):1", 3, 0, None),
                    occurrence(5, "Ell (mirror):2", 3, 0, Some("reference")),
                ],
            ),
        ],
        vec![metadata(1, "normal", None, None), metadata(3, "normal", None, None)],
        vec![bom_row("normal", 1, 1, None), bom_row("normal", 3, 1, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.bodies[2].state, "skipped");
    assert_eq!(report.bodies[2].reason.as_deref(), Some("reference placement"));
    assert_eq!(report.bodies[1].state, "part");
}

#[test]
fn a_phantom_component_without_a_row_counts_its_bodies() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Ph", "shelf"), placed("Ph (Ph:2)", "Ph")]).with_components(design_components(
        vec![
            root_component(&[]),
            component(
                1,
                "Ph",
                0,
                &["Ph"],
                vec![occurrence(2, "Ph:1", 1, 0, None), occurrence(3, "Ph:2", 1, 0, None)],
            ),
        ],
        vec![metadata(1, "phantom", None, None)],
        Vec::new(),
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.parts.len(), 1);
    assert_eq!((report.parts[0].name.as_str(), report.parts[0].count), ("Ph", 2));
}

#[test]
fn a_design_without_components_splits_as_before() {
    // The 15 bodies of the CheckStand design, in the root component, with no BOM row of a part.
    // The flats are fixtures, so the parts are those of the fixtures, not of the real design.
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cases = [
        ("Side L", "shelf"),
        ("Side R", "shelf_copy"),
        ("Modesty", "shelf_turned90"),
        ("TB Bottom", "small"),
        ("TB Front", "door"),
        ("TB Front (1)", "door_copy"),
        ("Cubby Bottom", "ell"),
        ("Cubby Top", "ell_mirror"),
        ("Cubby Div 1", "angled30"),
        ("Cubby Div 2", "round"),
        ("Cubby Div 3", "round_mirror"),
        ("Cubby Div 4", "round_turned23"),
        ("Cubby Div 5", "strip"),
        ("Top", "holed"),
        ("Cubby Back", "thick"),
    ];
    let names: Vec<&str> = cases.iter().map(|(name, _)| *name).collect();
    let bodies: Vec<Body> = cases.iter().map(|(name, fixture_name)| body(name, fixture_name)).collect();
    let mut root_json = root_component(&names);
    root_json["name"] = json!("CheckStand");
    let cli = StandIn::new(bodies).with_components(design_components(
        vec![root_json],
        Vec::new(),
        vec![bom_row("normal", 0, 1, None)],
    ));
    let report = run_split(&mut ws, &design, &cli);
    assert_eq!(report.components_note, None);
    assert!(report.bodies.iter().all(|b| b.state == "part" && b.component.is_none()));
    let summary: Vec<(String, usize, String)> = report
        .parts
        .iter()
        .map(|p| (p.name.clone(), p.count, p.path.clone()))
        .collect();
    let expected: Vec<(String, usize, String)> = [
        ("Side L", 4),
        ("TB Bottom", 1),
        ("TB Front", 2),
        ("Cubby Bottom", 1),
        ("Cubby Top", 1),
        ("Cubby Div", 2),
        ("Cubby Div 3", 1),
        ("Cubby Div 5", 1),
        ("Top", 1),
        ("Cubby Back", 1),
    ]
    .iter()
    .map(|(name, count)| (name.to_string(), *count, format!("Proj/Parts/Stand/{name}.dxf")))
    .collect();
    assert_eq!(summary, expected);
    assert_eq!(report.parts.iter().map(|p| p.count).sum::<usize>(), 15);
}

#[test]
fn a_component_with_every_placement_purchased_makes_no_part() {
    let (root, server) = split_setup();
    let mut ws = Workspace::open(root.path(), &server, holder()).unwrap();
    let design = add_design(&mut ws, b"design");
    let cli = StandIn::new(vec![body("Normal", "shelf"), placed("Normal (Normal:2)", "Normal")]).with_components(
        design_components(
            vec![
                root_component(&[]),
                component(
                    1,
                    "Normal",
                    0,
                    &["Normal"],
                    vec![
                        occurrence(2, "Normal:1", 1, 0, Some("purchased")),
                        occurrence(3, "Normal:2", 1, 0, Some("purchased")),
                    ],
                ),
            ],
            vec![metadata(1, "normal", None, None)],
            vec![bom_row("purchased", 1, 2, None)],
        ),
    );
    let report = run_split(&mut ws, &design, &cli);
    assert!(report.parts.is_empty());
    assert!(report.bodies.iter().all(|b| b.state == "skipped"));
    assert!(report.bodies.iter().all(|b| b.reason.as_deref() == Some("purchased placement")));
    assert!(cli.bodies_sent.borrow().is_empty());
}
