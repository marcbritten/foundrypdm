//! The links in a SolidCraft design (`.sc`) and drawing (`.scdwg`): see `pdm_agent_core::links`.
//!
//! The count of a link is the number of rows of the design's `occurrences` whose `component` is the
//! link id: a part placed twice with "reuse" has one link and two rows. A linked design inside a
//! local component counts once for each of its own rows. The placements of that component are not
//! multiplied in.
//!
//! Checked against solidcraft-cli 0.58.0 and 0.59.0 (2026-12-11), and 0.62.0 (2026-12-14):
//! - **Design:** `document.json` holds `links`, an object from a link id to a link with its `path`
//!   (relative to the design's folder, `/`-separated). A design's drawings are `drawings/<id>.json`
//!   entries of the ZIP, or the top-level `drawings` array of a plain JSON design. Each drawing
//!   holds `sources`, and a source with a `path` names a file (a source with no path is the design).
//! - **Drawing file:** a `.scdwg` ZIP holds `drawing.json`, with the same `sources`.
//! - **Plain JSON:** a design or drawing may be JSON, not a ZIP. [`crate::stamp::document_json`]
//!   is not used for that: the file is read as it is.

use crate::stamp::{document_json, zip_entry, zip_names, MAX_DOCUMENT};
use pdm_agent_core::links::{DesignLinks, FileLink};
use pdm_agent_core::server::BomType;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The links a design or drawing file holds, from its bytes.
pub fn read_file_links(bytes: &[u8]) -> Result<Vec<FileLink>, String> {
    if bytes.starts_with(b"PK\x03\x04") {
        return read_zip_links(bytes);
    }
    let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("the file doesn't parse as JSON: {e}"))?;
    let format = v.get("format").and_then(Value::as_str).unwrap_or("");
    if format.starts_with("solidcraft-drawing/") {
        return sources_of(&v);
    }
    let mut out = links_of(&v)?;
    match v.get("drawings") {
        None | Some(Value::Null) => {}
        Some(Value::Array(drawings)) => {
            for d in drawings {
                out.extend(sources_of(d)?);
            }
        }
        Some(_) => return Err("its drawings isn't an array".into()),
    }
    Ok(out)
}

/// The links of a ZIP design or drawing file.
fn read_zip_links(bytes: &[u8]) -> Result<Vec<FileLink>, String> {
    let names = zip_names(bytes)?;
    if names.iter().any(|n| n == "drawing.json") {
        let drawing = zip_entry(bytes, "drawing.json", MAX_DOCUMENT)?;
        return sources_of(&parse("drawing.json", &drawing)?);
    }
    if !names.iter().any(|n| n == "document.json") {
        return Err("the ZIP has neither document.json nor drawing.json".into());
    }
    let doc = document_json(bytes)?;
    let mut out = links_of(&parse("document.json", &doc)?)?;
    let mut drawings: Vec<&String> = names.iter().filter(|n| n.starts_with("drawings/") && n.ends_with(".json")).collect();
    drawings.sort();
    for name in drawings {
        let entry = zip_entry(bytes, name, MAX_DOCUMENT)?;
        out.extend(sources_of(&parse(name, &entry)?)?);
    }
    Ok(out)
}

fn parse(name: &str, bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("{name} doesn't parse: {e}"))
}

/// The component links of a design: the `links` object, in the order of its link ids as numbers.
/// Ids that are not numbers come after the others, in text order. A link gets one entry for each
/// BOM type its placements have, with the count of that type. A link with no placement counts once,
/// with its component's type.
fn links_of(v: &Value) -> Result<Vec<FileLink>, String> {
    let links = match v.get("links") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("its links isn't an object or null".into()),
    };
    let tree = Tree::of(v);
    let mut ids: Vec<(&String, &Value)> = links.iter().collect();
    ids.sort_by_key(|(id, _)| id_order(id));
    let mut out = Vec::with_capacity(ids.len());
    // Whether a local component hides its contents does not depend on the link, so one table serves all links.
    let mut memo = HashMap::new();
    for (id, link) in ids {
        let path = link.get("path").and_then(Value::as_str).ok_or_else(|| format!("link {id} has no path text"))?;
        let number = id.parse::<u64>().ok().filter(|n| *n != 0);
        let rows: &[usize] = number.and_then(|n| tree.placed.get(&n)).map_or(&[], Vec::as_slice);
        if rows.is_empty() {
            let (bom_type, unknown_bom_type) = tree.component_type(number.unwrap_or(0));
            out.push(FileLink { path: path.to_string(), from_drawing: false, count: 1, bom_type, unknown_bom_type });
            continue;
        }
        // Each placement counts once under its type. The types go in a fixed order.
        let mut types: BTreeMap<(BomType, Option<String>), u32> = BTreeMap::new();
        for &i in rows {
            let key = tree.link_row_type(i, &mut memo);
            let n = types.entry(key).or_insert(0);
            *n = n.saturating_add(1);
        }
        for ((bom_type, unknown_bom_type), count) in types {
            out.push(FileLink { path: path.to_string(), from_drawing: false, count: count.max(1), bom_type, unknown_bom_type });
        }
    }
    Ok(out)
}

/// The most levels of local components that the reader follows. SolidCraft places at most 64 levels.
const MAX_NESTING: usize = 64;

/// The BOM part of a design: its components' own types, and its placement rows (the `occurrences`).
struct Tree {
    /// Each component number, with the text of its `metadata.bom_type` when it has one.
    components: HashMap<u64, Option<String>>,
    /// Each placement row, in file order.
    rows: Vec<Row>,
    /// The row indexes of each component number (the component a row places).
    placed: HashMap<u64, Vec<usize>>,
}

/// One placement row: the component it places, the component that holds it (0 at the top), and
/// its own `bom_type` text when it has one.
struct Row {
    component: u64,
    parent: u64,
    bom_type: Option<String>,
}

impl Tree {
    fn of(v: &Value) -> Tree {
        let mut components = HashMap::new();
        if let Some(Value::Array(list)) = v.get("components") {
            for c in list {
                if let Some(id) = c.get("id").and_then(Value::as_u64) {
                    components.insert(id, text_of(c.get("metadata").and_then(|m| m.get("bom_type"))));
                }
            }
        }
        let mut rows = Vec::new();
        let mut placed: HashMap<u64, Vec<usize>> = HashMap::new();
        if let Some(Value::Array(list)) = v.get("occurrences") {
            for row in list {
                let Some(component) = row.get("component").and_then(Value::as_u64) else { continue };
                let parent = row.get("parent").and_then(Value::as_u64).unwrap_or(0);
                let bom_type = text_of(row.get("bom_type"));
                placed.entry(component).or_default().push(rows.len());
                rows.push(Row { component, parent, bom_type });
            }
        }
        Tree { components, rows, placed }
    }

    /// The type of a component by its own metadata. Unknown, or none, counts as normal.
    fn component_type(&self, number: u64) -> (BomType, Option<String>) {
        type_of(self.components.get(&number).and_then(Option::as_deref))
    }

    /// The type of a row: its own `bom_type` when it has one, else the component's.
    fn row_type(&self, i: usize) -> (BomType, Option<String>) {
        let row = &self.rows[i];
        match &row.bom_type {
            Some(_) => type_of(row.bom_type.as_deref()),
            None => self.component_type(row.component),
        }
    }

    /// Whether a local component hides its contents: every placement of it is `reference` or
    /// `purchased`, or sits inside a component that hides its contents. A component with no
    /// placement is hidden by its own type. Each answer is kept. A cycle, and a nesting of more than
    /// [`MAX_NESTING`] levels, count as not hidden.
    fn hides(&self, component: u64, memo: &mut HashMap<u64, bool>, stack: &mut Vec<u64>) -> bool {
        if component == 0 {
            return false;
        }
        if let Some(known) = memo.get(&component) {
            return *known;
        }
        if stack.contains(&component) || stack.len() >= MAX_NESTING {
            return false;
        }
        stack.push(component);
        let hidden = match self.placed.get(&component) {
            None => is_hiding(self.component_type(component).0),
            Some(rows) => rows.iter().all(|&i| {
                let row = &self.rows[i];
                is_hiding(self.row_type(i).0) || self.hides(row.parent, memo, stack)
            }),
        };
        stack.pop();
        memo.insert(component, hidden);
        hidden
    }

    /// The type of the uses that row `i` makes, when it is a link: `reference` when a local
    /// component around it hides its contents, else its own type.
    fn link_row_type(&self, i: usize, memo: &mut HashMap<u64, bool>) -> (BomType, Option<String>) {
        let parent = self.rows[i].parent;
        if self.hides(parent, memo, &mut Vec::new()) {
            return (BomType::Reference, None);
        }
        self.row_type(i)
    }
}

/// `reference` and `purchased` hide what they hold.
fn is_hiding(bom_type: BomType) -> bool {
    matches!(bom_type, BomType::Reference | BomType::Purchased)
}

/// A `bom_type` text as the file holds it. An empty text is no text.
fn text_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string)
}

/// A type text as a type. A word that is not one of the five counts as normal, and the word is
/// kept, so that the note can name it.
fn type_of(text: Option<&str>) -> (BomType, Option<String>) {
    match text {
        None => (BomType::Normal, None),
        Some(word) => match BomType::parse(word) {
            Some(bom_type) => (bom_type, None),
            None => (BomType::Normal, Some(word.to_string())),
        },
    }
}

/// Whether a design has bodies of its own: `None` without a `features` list, else true when a body
/// is left after the features. A feature that is suppressed is skipped. A `body_transfer` takes its
/// bodies away when `from` is 0 and gives them when `to` is 0. Any other feature with no component
/// (or component 0) gives its `body_names`.
fn bodies_of(v: &Value) -> Option<bool> {
    let features = v.get("features")?.as_array()?;
    let names_of = |f: &Value, key: &str| -> Vec<String> {
        f.get(key).and_then(Value::as_array).map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
    };
    let mut bodies: BTreeSet<String> = BTreeSet::new();
    for f in features {
        if f.get("suppressed").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if f.get("type").and_then(Value::as_str) == Some("body_transfer") {
            if f.get("from").and_then(Value::as_u64) == Some(0) {
                for name in names_of(f, "bodies") {
                    bodies.remove(&name);
                }
            }
            if f.get("to").and_then(Value::as_u64) == Some(0) {
                bodies.extend(names_of(f, "bodies"));
            }
        } else if f.get("component").and_then(Value::as_u64).unwrap_or(0) == 0 {
            bodies.extend(names_of(f, "body_names"));
        }
    }
    Some(!bodies.is_empty())
}

/// Whether the design in `bytes` has bodies of its own. None for a drawing, a file that does not
/// read, and a design with no `features` list. See [`bodies_of`].
pub fn own_bodies_of(bytes: &[u8]) -> Option<bool> {
    let doc = if bytes.starts_with(b"PK\x03\x04") {
        if !zip_names(bytes).ok()?.iter().any(|n| n == "document.json") {
            return None;
        }
        zip_entry(bytes, "document.json", MAX_DOCUMENT).ok()?
    } else {
        bytes.to_vec()
    };
    let v: Value = serde_json::from_slice(&doc).ok()?;
    if v.get("format").and_then(Value::as_str).is_some_and(|f| f.starts_with("solidcraft-drawing/")) {
        return None;
    }
    bodies_of(&v)
}

/// Sorts link ids: numbers first, by value; then the rest, by text.
fn id_order(id: &str) -> (u8, u64, String) {
    match id.parse::<u64>() {
        Ok(n) => (0, n, String::new()),
        Err(_) => (1, 0, id.to_string()),
    }
}

/// The source paths of a drawing (its `sources`). A source with no path, or an empty one, is left out.
fn sources_of(v: &Value) -> Result<Vec<FileLink>, String> {
    let sources = match v.get("sources") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("its sources isn't an array".into()),
    };
    Ok(sources
        .iter()
        .filter_map(|s| s.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()))
        .map(|path| FileLink { path: path.to_string(), from_drawing: true, count: 1, bom_type: BomType::Normal, unknown_bom_type: None })
        .collect())
}

/// The design and drawing reader for SolidCraft's file types.
pub struct SolidCraftLinks {
    extensions: Vec<String>,
}

impl SolidCraftLinks {
    /// `extensions` are the design file types; `scdwg` is always added. Each is kept once, lower case.
    pub fn new(extensions: Vec<String>) -> Self {
        let mut out: Vec<String> = Vec::new();
        for e in extensions.into_iter().map(|e| e.to_lowercase()).chain(std::iter::once("scdwg".to_string())) {
            if !out.contains(&e) {
                out.push(e);
            }
        }
        SolidCraftLinks { extensions: out }
    }
}

impl DesignLinks for SolidCraftLinks {
    fn extensions(&self) -> Vec<String> {
        self.extensions.clone()
    }

    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String> {
        read_file_links(bytes)
    }

    fn own_bodies(&self, bytes: &[u8]) -> Option<bool> {
        own_bodies_of(bytes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stamp::tests::zip;

    fn link(path: &str, from_drawing: bool) -> FileLink {
        FileLink { path: path.into(), from_drawing, count: 1, bom_type: BomType::Normal, unknown_bom_type: None }
    }

    fn link_n(path: &str, count: u32) -> FileLink {
        FileLink { path: path.into(), from_drawing: false, count, bom_type: BomType::Normal, unknown_bom_type: None }
    }

    fn assembly() -> Vec<u8> {
        let doc = serde_json::json!({
            "features": [],
            "links": {
                "1": {"feature": 3, "file_sha256": "content-v1:fc45", "inherited": [], "path": "plate.sc", "source_names": ["plate"]},
                "4": {"feature": 6, "file_sha256": "content-v1:aa11", "inherited": [], "path": "../Lib/bolt.sc", "source_names": ["bolt"]},
            },
        });
        let drawing = serde_json::json!({
            "format": "solidcraft-drawing/18",
            "sources": [
                {"id": "3907ea72sbtkc", "path": "../Lib/bolt.sc"},
                {"id": "3907ea72sbtkd"},
            ],
        });
        zip(&[
            ("container.json", br#"{"format":"solidcraft-container/1"}"#, false),
            ("document.json", doc.to_string().as_bytes(), true),
            ("drawings/02gnsf85j8vgk.json", drawing.to_string().as_bytes(), true),
        ])
    }

    #[test]
    fn a_design_gives_its_components_then_its_drawings() {
        let got = read_file_links(&assembly()).unwrap();
        assert_eq!(got, vec![link("plate.sc", false), link("../Lib/bolt.sc", false), link("../Lib/bolt.sc", true)]);
    }

    #[test]
    fn link_ids_sort_as_numbers() {
        let doc = serde_json::json!({"links": {"10": {"path": "ten.sc"}, "9": {"path": "nine.sc"}}});
        let sc = zip(&[("document.json", doc.to_string().as_bytes(), true)]);
        assert_eq!(read_file_links(&sc).unwrap(), vec![link("nine.sc", false), link("ten.sc", false)]);
    }

    #[test]
    fn a_drawing_file_gives_its_source() {
        let drawing = serde_json::json!({"sources": [{"id": "x", "path": "../plate.sc"}]});
        let scdwg = zip(&[
            ("container.json", br#"{"content":"drawing","format":"solidcraft-container/1"}"#, false),
            ("drawing.json", drawing.to_string().as_bytes(), true),
        ]);
        assert_eq!(read_file_links(&scdwg).unwrap(), vec![link("../plate.sc", true)]);
    }

    #[test]
    fn a_part_with_no_links_gives_none() {
        let null = zip(&[("document.json", br#"{"features":[],"links":null}"#, true)]);
        assert_eq!(read_file_links(&null).unwrap(), Vec::new());
        let missing = zip(&[("document.json", br#"{"features":[]}"#, true)]);
        assert_eq!(read_file_links(&missing).unwrap(), Vec::new());
    }

    #[test]
    fn plain_json_design_and_drawing() {
        let design = serde_json::json!({
            "links": {"2": {"path": "a.sc"}},
            "drawings": [{"sources": [{"path": "a.sc"}, {"path": ""}]}],
        });
        assert_eq!(read_file_links(design.to_string().as_bytes()).unwrap(), vec![link("a.sc", false), link("a.sc", true)]);
        let drawing = serde_json::json!({"format": "solidcraft-drawing/21", "sources": [{"path": "../plate.sc"}]});
        assert_eq!(read_file_links(drawing.to_string().as_bytes()).unwrap(), vec![link("../plate.sc", true)]);
    }

    #[test]
    fn errors_say_what_is_wrong() {
        let no_document = zip(&[("container.json", b"{}", false)]);
        assert!(read_file_links(&no_document).unwrap_err().contains("neither document.json nor drawing.json"));
        let broken = zip(&[("document.json", b"{ not json", true)]);
        assert!(read_file_links(&broken).unwrap_err().contains("doesn't parse"));
        let links_list = zip(&[("document.json", br#"{"links":[1]}"#, true)]);
        assert!(read_file_links(&links_list).unwrap_err().contains("links isn't an object"));
        let sources_obj = zip(&[("drawing.json", br#"{"sources":{}}"#, true)]);
        assert!(read_file_links(&sources_obj).unwrap_err().contains("sources isn't an array"));
    }

    #[test]
    fn the_extensions_are_lower_case_once_and_include_scdwg() {
        let links = SolidCraftLinks::new(vec!["SC".into(), "sc".into()]);
        assert_eq!(links.extensions(), vec!["sc".to_string(), "scdwg".to_string()]);
    }

    #[test]
    fn a_part_placed_twice_with_reuse_counts_two() {
        let doc = serde_json::json!({
            "links": {"1": {"path": "bolt.sc"}},
            "occurrences": [{"id": 2, "component": 1, "parent": 0}, {"id": 3, "component": 1, "parent": 0}],
        });
        assert_eq!(read_file_links(doc.to_string().as_bytes()).unwrap(), vec![link_n("bolt.sc", 2)]);
    }

    #[test]
    fn two_links_to_one_part_give_two_entries_with_count_one() {
        let doc = serde_json::json!({
            "links": {"1": {"path": "bolt.sc"}, "4": {"path": "bolt.sc"}},
            "occurrences": [{"id": 2, "component": 1}, {"id": 5, "component": 4}],
        });
        assert_eq!(read_file_links(doc.to_string().as_bytes()).unwrap(), vec![link_n("bolt.sc", 1), link_n("bolt.sc", 1)]);
    }

    #[test]
    fn a_link_with_no_row_counts_one() {
        let doc = serde_json::json!({"links": {"7": {"path": "nut.sc"}}, "occurrences": [{"id": 2, "component": 1}]});
        assert_eq!(read_file_links(doc.to_string().as_bytes()).unwrap(), vec![link_n("nut.sc", 1)]);
    }

    #[test]
    fn occurrences_that_are_not_an_array_count_one() {
        let doc = serde_json::json!({"links": {"1": {"path": "bolt.sc"}}, "occurrences": {"component": 1}});
        assert_eq!(read_file_links(doc.to_string().as_bytes()).unwrap(), vec![link_n("bolt.sc", 1)]);
    }

    #[test]
    fn a_zip_design_with_reuse_counts_two() {
        let doc = serde_json::json!({
            "links": {"1": {"path": "bolt.sc"}},
            "occurrences": [{"id": 2, "component": 1, "parent": 0}, {"id": 3, "component": 1, "parent": 0}],
        });
        let sc = zip(&[("document.json", doc.to_string().as_bytes(), true)]);
        assert_eq!(read_file_links(&sc).unwrap(), vec![link_n("bolt.sc", 2)]);
    }

    /// Writes a small assembly with a drawing through the installed solidcraft-cli, and reads its
    /// links. Only with `PDM_LIVE_SOLIDCRAFT=1`; `PDM_SOLIDCRAFT_CLI` names the CLI, else
    /// `solidcraft-cli` on the path.
    #[test]
    fn live_links_are_read_from_designs_the_cli_saves() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("solidcraft-cli"));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Lib")).unwrap();
        std::fs::create_dir_all(root.join("Job/drawings")).unwrap();
        let run = |script: serde_json::Value, input: Option<&std::path::Path>, save: &std::path::Path| {
            let script_path = root.join("script.json");
            std::fs::write(&script_path, script.to_string()).unwrap();
            let mut cmd = std::process::Command::new(&cli);
            cmd.arg("run").arg(&script_path);
            if let Some(input) = input {
                cmd.arg("--in").arg(input);
            }
            cmd.arg("--save").arg(save).arg("--quiet");
            let status = cmd.status().unwrap();
            assert!(status.success(), "solidcraft-cli run for {}: {status}", save.display());
        };
        let box_cmd = serde_json::json!({"command": "solid.box", "params": {"length": "20 mm", "width": "10 mm", "height": "5 mm"}});
        let bolt = root.join("Lib/bolt.sc");
        let plate = root.join("Job/plate.sc");
        let asm = root.join("Job/asm.sc");
        let dwg = root.join("Job/drawings/plate.scdwg");
        run(serde_json::json!({"commands": [box_cmd.clone()]}), None, &bolt);
        run(serde_json::json!({"commands": [box_cmd]}), None, &plate);
        let abs = |p: &std::path::Path| p.to_string_lossy().into_owned();
        run(
            serde_json::json!({"commands": [
                {"command": "component.insert_design", "params": {"path": abs(&plate), "name": "Plate"}},
                {"command": "component.insert_design", "params": {"path": abs(&bolt), "name": "Bolt1", "translate": [0, 0, 10]}},
                {"command": "component.insert_design", "params": {"path": abs(&bolt), "name": "Bolt2", "translate": [0, 0, 20], "reuse": true}},
                {"command": "drawing.create", "params": {"name": "BoltSheet", "source": abs(&bolt), "standard_views": true}},
            ]}),
            None,
            &asm,
        );
        run(
            serde_json::json!({"commands": [
                {"command": "drawing.create", "params": {"name": "PlateDwg", "standard_views": true}},
                {"command": "drawing.save_file", "params": {"path": abs(&dwg)}},
            ]}),
            Some(&plate),
            &plate,
        );
        let asm_links = read_file_links(&std::fs::read(&asm).unwrap()).unwrap();
        eprintln!("asm.sc links: {asm_links:?}");
        // Bolt2 reuses Bolt1's link: one link with two placements.
        assert_eq!(asm_links, vec![link("plate.sc", false), link_n("../Lib/bolt.sc", 2), link("../Lib/bolt.sc", true)]);
        let dwg_links = read_file_links(&std::fs::read(&dwg).unwrap()).unwrap();
        eprintln!("plate.scdwg links: {dwg_links:?}");
        assert_eq!(dwg_links, vec![link("../plate.sc", true)]);
        let bolt_links = read_file_links(&std::fs::read(&bolt).unwrap()).unwrap();
        eprintln!("bolt.sc links: {bolt_links:?}");
        assert_eq!(bolt_links, Vec::new());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod bom_tests {
    use super::*;
    use crate::stamp::tests::zip;

    /// One link `id` to `path`, as the `links` object holds it.
    fn links(list: &[(&str, &str)]) -> Value {
        let map: serde_json::Map<String, Value> = list.iter().map(|(id, path)| (id.to_string(), serde_json::json!({ "path": path }))).collect();
        Value::Object(map)
    }

    fn read(doc: &Value) -> Vec<FileLink> {
        read_file_links(doc.to_string().as_bytes()).unwrap()
    }

    /// The (path, type, count, unknown word) of each entry.
    fn shape(list: &[FileLink]) -> Vec<(String, BomType, u32, Option<String>)> {
        list.iter().map(|f| (f.path.clone(), f.bom_type, f.count, f.unknown_bom_type.clone())).collect()
    }

    fn s(path: &str, bom_type: BomType, count: u32) -> (String, BomType, u32, Option<String>) {
        (path.into(), bom_type, count, None)
    }

    #[test]
    fn a_placement_takes_its_occurrence_type_then_its_component_type_then_normal() {
        let doc = serde_json::json!({
            "components": [{"id": 1, "metadata": {"bom_type": "phantom"}}, {"id": 2}],
            "occurrences": [
                {"id": 3, "component": 1, "parent": 0},
                {"id": 4, "component": 1, "parent": 0, "bom_type": "reference"},
                {"id": 5, "component": 2, "parent": 0, "bom_type": "purchased"},
                {"id": 6, "component": 2, "parent": 0},
            ],
            "links": links(&[("1", "a.sc"), ("2", "b.sc")]),
        });
        assert_eq!(
            shape(&read(&doc)),
            vec![s("a.sc", BomType::Phantom, 1), s("a.sc", BomType::Reference, 1), s("b.sc", BomType::Normal, 1), s("b.sc", BomType::Purchased, 1)]
        );
    }

    #[test]
    fn a_text_occurrence_type_wins_even_when_unknown_and_an_empty_text_is_no_text() {
        let doc = serde_json::json!({
            "components": [{"id": 1, "metadata": {"bom_type": "purchased"}}],
            "occurrences": [
                {"id": 3, "component": 1, "parent": 0, "bom_type": "weird"},
                {"id": 4, "component": 1, "parent": 0, "bom_type": ""},
            ],
            "links": links(&[("1", "a.sc")]),
        });
        assert_eq!(
            shape(&read(&doc)),
            vec![
                ("a.sc".into(), BomType::Normal, 1, Some("weird".into())),
                ("a.sc".into(), BomType::Purchased, 1, None),
            ]
        );
    }

    #[test]
    fn a_link_with_no_placement_counts_once_with_its_component_type() {
        let doc = serde_json::json!({
            "components": [{"id": 7, "metadata": {"bom_type": "purchased"}}],
            "occurrences": [],
            "links": links(&[("7", "bearing.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("bearing.sc", BomType::Purchased, 1)]);
    }

    #[test]
    fn an_all_normal_design_gives_one_entry_per_link_with_its_count() {
        let doc = serde_json::json!({
            "occurrences": [{"id": 2, "component": 1, "parent": 0}, {"id": 3, "component": 1, "parent": 0}],
            "links": links(&[("1", "bolt.sc")]),
        });
        assert_eq!(read(&doc), vec![FileLink { path: "bolt.sc".into(), from_drawing: false, count: 2, bom_type: BomType::Normal, unknown_bom_type: None }]);
    }

    #[test]
    fn a_link_inside_a_purchased_local_component_is_reference() {
        // Component 5 is a local part, placed once as purchased. Link 6 is placed inside it.
        let doc = serde_json::json!({
            "components": [{"id": 5, "name": "sub"}, {"id": 6}],
            "occurrences": [
                {"id": 2, "component": 5, "parent": 0, "bom_type": "purchased"},
                {"id": 3, "component": 6, "parent": 5},
            ],
            "links": links(&[("6", "inner.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("inner.sc", BomType::Reference, 1)]);
    }

    #[test]
    fn a_link_inside_a_purchased_component_at_any_level_is_reference() {
        // Component 6 sits in component 5, and 5 is purchased at the top. Link 7 sits in 6.
        let doc = serde_json::json!({
            "components": [{"id": 5}, {"id": 6}, {"id": 7}],
            "occurrences": [
                {"id": 2, "component": 5, "parent": 0, "bom_type": "purchased"},
                {"id": 3, "component": 6, "parent": 5},
                {"id": 4, "component": 7, "parent": 6},
            ],
            "links": links(&[("7", "deep.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("deep.sc", BomType::Reference, 1)]);
    }

    #[test]
    fn a_link_inside_a_local_phantom_or_normal_component_keeps_its_own_type() {
        let doc = serde_json::json!({
            "components": [{"id": 5, "metadata": {"bom_type": "phantom"}}, {"id": 6, "metadata": {"bom_type": "inseparable"}}],
            "occurrences": [
                {"id": 2, "component": 5, "parent": 0},
                {"id": 3, "component": 6, "parent": 5},
                {"id": 4, "component": 7, "parent": 0},
            ],
            "links": links(&[("6", "in.sc"), ("7", "norm.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("in.sc", BomType::Inseparable, 1), s("norm.sc", BomType::Normal, 1)]);
    }

    #[test]
    fn a_local_component_with_no_placement_hides_by_its_own_type() {
        let doc = serde_json::json!({
            "components": [{"id": 5, "metadata": {"bom_type": "reference"}}, {"id": 6}],
            "occurrences": [{"id": 3, "component": 6, "parent": 5}],
            "links": links(&[("6", "in.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("in.sc", BomType::Reference, 1)]);
    }

    #[test]
    fn a_placement_cycle_is_not_hidden_and_does_not_loop() {
        // Component 5 sits in 6 and 6 sits in 5. Link 7 sits in 5.
        let doc = serde_json::json!({
            "components": [{"id": 5}, {"id": 6}, {"id": 7}],
            "occurrences": [
                {"id": 2, "component": 5, "parent": 6},
                {"id": 3, "component": 6, "parent": 5},
                {"id": 4, "component": 7, "parent": 5},
            ],
            "links": links(&[("7", "c.sc")]),
        });
        assert_eq!(shape(&read(&doc)), vec![s("c.sc", BomType::Normal, 1)]);
    }

    #[test]
    fn many_links_in_a_component_with_many_placements_read_in_linear_time() {
        // 2,000 links in one local component that is placed 50,000 times as purchased. Reading every
        // placement again for each link would take 100 million steps.
        let mut occurrences: Vec<Value> = (0..50_000).map(|i| serde_json::json!({"id": 100_000 + i, "component": 5, "parent": 0, "bom_type": "purchased"})).collect();
        let mut list = serde_json::Map::new();
        for n in 10..2_010 {
            occurrences.push(serde_json::json!({"id": 200_000 + n, "component": n, "parent": 5}));
            list.insert(n.to_string(), serde_json::json!({ "path": format!("p{n}.sc") }));
        }
        let doc = serde_json::json!({ "components": [{"id": 5}], "occurrences": occurrences, "links": list });
        let start = std::time::Instant::now();
        let found = links_of(&doc).unwrap();
        assert_eq!(found.len(), 2_000);
        assert!(found.iter().all(|l| l.bom_type == BomType::Reference));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "took {:?}", start.elapsed());
    }

    #[test]
    fn a_drawing_source_is_always_normal() {
        let drawing = serde_json::json!({"format": "solidcraft-drawing/21", "sources": [{"path": "../plate.sc"}]});
        assert_eq!(read(&drawing), vec![FileLink { path: "../plate.sc".into(), from_drawing: true, count: 1, bom_type: BomType::Normal, unknown_bom_type: None }]);
    }

    #[test]
    fn own_bodies_follow_the_features() {
        let with = |features: Value| serde_json::json!({ "features": features }).to_string().into_bytes();
        // A feature with no component makes a body.
        assert_eq!(own_bodies_of(&with(serde_json::json!([{"type": "solid", "body_names": ["bolt"]}]))), Some(true));
        // A feature with a component only places a linked design.
        assert_eq!(own_bodies_of(&with(serde_json::json!([{"component": 1, "body_names": ["bolt"]}]))), Some(false));
        // A suppressed feature is skipped.
        assert_eq!(own_bodies_of(&with(serde_json::json!([{"suppressed": true, "body_names": ["x"]}]))), Some(false));
        // A body transfer takes a body away when from is 0, and adds one when to is 0.
        assert_eq!(
            own_bodies_of(&with(serde_json::json!([{"body_names": ["a"]}, {"type": "body_transfer", "from": 0, "to": 1, "bodies": ["a"]}]))),
            Some(false)
        );
        assert_eq!(own_bodies_of(&with(serde_json::json!([{"type": "body_transfer", "from": 1, "to": 0, "bodies": ["a"]}]))), Some(true));
        // No features list, or no design, gives None.
        assert_eq!(own_bodies_of(br#"{"links": {}}"#), None);
        assert_eq!(own_bodies_of(b"not json"), None);
        assert_eq!(own_bodies_of(br#"{"format": "solidcraft-drawing/21", "features": []}"#), None);
        assert_eq!(own_bodies_of(&with(serde_json::json!([]))), Some(false));
    }

    #[test]
    fn own_bodies_of_a_zip_design_read_document_json() {
        let doc = serde_json::json!({"features": [{"type": "solid", "body_names": ["plate"]}]});
        let sc = zip(&[("container.json", br#"{"format":"solidcraft-container/1"}"#, false), ("document.json", doc.to_string().as_bytes(), true)]);
        assert_eq!(own_bodies_of(&sc), Some(true));
        let drawing = zip(&[("drawing.json", br#"{"sources":[]}"#, true)]);
        assert_eq!(own_bodies_of(&drawing), None);
        assert_eq!(SolidCraftLinks::new(vec!["sc".into()]).own_bodies(&sc), Some(true));
    }
}
