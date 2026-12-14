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
use serde_json::Value;
use std::collections::HashMap;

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
/// Ids that are not numbers come after the others, in text order. A link's count is the number of
/// `occurrences` rows that place its component (the link id); with none, it is 1.
fn links_of(v: &Value) -> Result<Vec<FileLink>, String> {
    let links = match v.get("links") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("its links isn't an object or null".into()),
    };
    let placed = placements(v);
    let mut ids: Vec<(&String, &Value)> = links.iter().collect();
    ids.sort_by_key(|(id, _)| id_order(id));
    let mut out = Vec::with_capacity(ids.len());
    for (id, link) in ids {
        let path = link.get("path").and_then(Value::as_str).ok_or_else(|| format!("link {id} has no path text"))?;
        let count = id.parse::<u64>().ok().filter(|n| *n != 0).and_then(|n| placed.get(&n).copied()).unwrap_or(1);
        out.push(FileLink { path: path.to_string(), from_drawing: false, count: count.max(1) });
    }
    Ok(out)
}

/// How many `occurrences` rows place each component number. A row with no number in `component`
/// is left out, and so is a missing or non-array `occurrences`.
fn placements(v: &Value) -> HashMap<u64, u32> {
    let mut placed: HashMap<u64, u32> = HashMap::new();
    if let Some(Value::Array(rows)) = v.get("occurrences") {
        for row in rows {
            if let Some(n) = row.get("component").and_then(Value::as_u64) {
                let c = placed.entry(n).or_insert(0);
                *c = c.saturating_add(1);
            }
        }
    }
    placed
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
        .map(|path| FileLink { path: path.to_string(), from_drawing: true, count: 1 })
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
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stamp::tests::zip;

    fn link(path: &str, from_drawing: bool) -> FileLink {
        FileLink { path: path.into(), from_drawing, count: 1 }
    }

    fn link_n(path: &str, count: u32) -> FileLink {
        FileLink { path: path.into(), from_drawing: false, count }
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
