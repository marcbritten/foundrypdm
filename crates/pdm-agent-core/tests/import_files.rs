//! The add with no design writes (`AddMode`), and the import of one file (`import_file`), with a
//! fake design type (`.dsn`): its first line is the design's metadata as JSON, then the body. The
//! metadata holds the design's values, a stamp under [`KEY`], and the paths it links (`links`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::links::{DesignLinks, FileLink};
use pdm_agent_core::server::BomType;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::props::{DesignProperties, DesignValues, SYNCED};
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::stamp::{DesignStamp, StampRead};
use pdm_agent_core::store::DesignRecord;
use pdm_agent_core::workspace::{AddMode, Imported, Workspace};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The stamp key the tests use.
const KEY: &str = "com.example.pdm-test";

/// Splits a `.dsn` file into its metadata object and its body.
fn split(bytes: &[u8]) -> Result<(Value, String), String> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let (first, body) = match text.split_once('\n') {
        Some((f, b)) => (f.to_string(), b.to_string()),
        None => (text.clone(), String::new()),
    };
    let meta: Value = serde_json::from_str(&first).map_err(|e| e.to_string())?;
    if !meta.is_object() {
        return Err("the first line is not a JSON object".into());
    }
    Ok((meta, body))
}

/// The design bytes with this metadata and body.
fn design(meta: Value, body: &str) -> Vec<u8> {
    format!("{meta}\n{body}").into_bytes()
}

/// The design's properties and stamp. Every write counts in `writes`.
#[derive(Clone)]
struct Dsn {
    writes: Arc<AtomicUsize>,
}

impl Dsn {
    fn edit(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
        let (mut meta, body) = split(&bytes)?;
        let obj = meta.as_object_mut().ok_or("the first line is not a JSON object")?;
        for (key, text) in values {
            if text.is_empty() {
                obj.remove(key);
            } else {
                obj.insert(key.clone(), Value::String(text.clone()));
            }
        }
        if let Some((key, id)) = stamp {
            obj.insert(key.to_string(), json!({ "design": id }));
        }
        std::fs::write(file, format!("{meta}\n{body}")).map_err(|e| e.to_string())
    }
}

impl DesignProperties for Dsn {
    fn extensions(&self) -> Vec<String> {
        vec!["dsn".into()]
    }

    fn read(&self, bytes: &[u8]) -> Result<DesignValues, String> {
        let (meta, _) = split(bytes)?;
        let mut values = BTreeMap::new();
        for key in SYNCED.iter().copied().chain(std::iter::once("part_number")) {
            if let Some(text) = meta.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()) {
                values.insert(key.to_string(), text.to_string());
            }
        }
        let part_number_expression = meta.get("part_number_expression").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
        Ok(DesignValues { values, part_number_expression })
    }

    fn write(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
        self.edit(file, values, stamp)
    }
}

impl DesignStamp for Dsn {
    fn extensions(&self) -> Vec<String> {
        vec!["dsn".into()]
    }

    fn read(&self, bytes: &[u8], key: &str) -> StampRead {
        let (meta, _) = match split(bytes) {
            Ok(m) => m,
            Err(why) => return StampRead::Unreadable(why),
        };
        match meta.get(key) {
            None => StampRead::NotStamped,
            Some(v) => match v.get("design").and_then(Value::as_str) {
                Some(id) => StampRead::Stamped(id.to_string()),
                None => StampRead::Unreadable("the stamp has no design id".into()),
            },
        }
    }

    fn write(&self, file: &Path, key: &str, id: &str) -> Result<(), String> {
        self.edit(file, &BTreeMap::new(), Some((key, id)))
    }
}

/// The links a `.dsn` file holds: the paths of its `links` array.
struct DsnLinks;

impl DesignLinks for DsnLinks {
    fn extensions(&self) -> Vec<String> {
        vec!["dsn".into()]
    }

    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String> {
        let (meta, _) = split(bytes)?;
        let list = meta.get("links").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|x| x.as_str())
            .map(|path| FileLink { path: path.to_string(), from_drawing: false, count: 1, bom_type: BomType::Normal, unknown_bom_type: None })
            .collect())
    }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

fn other() -> Holder {
    Holder { user: "designer".into(), host: "PC2".into() }
}

/// This computer's empty root and an empty server, with the property, stamp and link steps on.
struct Lab {
    root: tempfile::TempDir,
    server: MemoryServer,
    writes: Arc<AtomicUsize>,
}

impl Lab {
    fn new() -> Lab {
        Lab { root: tempfile::tempdir().unwrap(), server: MemoryServer::new(), writes: Arc::new(AtomicUsize::new(0)) }
    }

    fn ws(&self) -> Workspace<'_> {
        let mut ws = Workspace::open(self.root.path(), &self.server, me()).unwrap();
        ws.set_design_properties(vec![Arc::new(Dsn { writes: Arc::clone(&self.writes) })]);
        ws.set_design_stamp(Some(KEY.into()), vec![Arc::new(Dsn { writes: Arc::clone(&self.writes) })]);
        ws.set_design_links(vec![Arc::new(DsnLinks)]);
        ws
    }

    /// Writes a local design at `path` and returns its local file.
    fn put(&self, path: &str, meta: Value, body: &str) -> PathBuf {
        self.put_bytes(path, &design(meta, body))
    }

    /// Writes `bytes` at `path` under this root, and returns the local file.
    fn put_bytes(&self, path: &str, bytes: &[u8]) -> PathBuf {
        let file = p(path).to_local(self.root.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        file
    }

    /// Adds a design at `path` on the server from another computer, with these bytes.
    fn server_item(&self, path: &str, bytes: &[u8]) -> pdm_agent_core::server::Item {
        self.server.add(&p(path), bytes, &other(), &[]).unwrap()
    }

    fn file(&self, path: &str) -> PathBuf {
        p(path).to_local(self.root.path())
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

fn no_writes() -> AddMode {
    AddMode { design_writes: false }
}

fn meta_of(bytes: &[u8]) -> Value {
    split(bytes).unwrap().0
}

fn stamp_in(bytes: &[u8]) -> Option<String> {
    meta_of(bytes).get(KEY)?.get("design")?.as_str().map(str::to_string)
}

#[test]
fn an_add_with_no_design_writes_writes_nothing_into_the_design() {
    let lab = Lab::new();
    let file = lab.put("A/Bracket.dsn", json!({"part_number": "ACME-1", "description": "Bracket", "material": "Oak"}), "body");
    let before = std::fs::read(&file).unwrap();
    let mut ws = lab.ws();
    let added = ws.add_with(&p("A/Bracket.dsn"), no_writes()).unwrap();
    assert_eq!(lab.writes(), 0);
    assert_eq!(std::fs::read(&file).unwrap(), before);
    let fields = lab.server.item_fields(&added.item.id).unwrap();
    assert_eq!(fields.part_number.as_deref(), Some("ACME-1"));
    assert_eq!(fields.description.as_deref(), Some("Bracket"));
    assert_eq!(ws.state().get(&p("A/Bracket.dsn")).unwrap().design, DesignRecord::Unstamped);
}

#[test]
fn an_add_with_design_writes_writes_the_stamp() {
    let lab = Lab::new();
    let file = lab.put("A/Bracket.dsn", json!({"part_number": "ACME-1", "description": "Bracket"}), "body");
    let mut ws = lab.ws();
    ws.add_with(&p("A/Bracket.dsn"), AddMode::default()).unwrap();
    assert_eq!(lab.writes(), 1);
    let bytes = std::fs::read(&file).unwrap();
    assert!(stamp_in(&bytes).is_some());
    assert!(matches!(ws.state().get(&p("A/Bracket.dsn")).unwrap().design, DesignRecord::Stamped(_)));
}

#[test]
fn a_taken_part_number_with_no_design_writes_is_numbered_by_the_server() {
    let lab = Lab::new();
    lab.put("A/First.dsn", json!({"part_number": "ACME-1"}), "first");
    lab.ws().add_with(&p("A/First.dsn"), AddMode::default()).unwrap();
    let file = lab.put("A/Bracket.dsn", json!({"part_number": "ACME-1"}), "body");
    let before = std::fs::read(&file).unwrap();
    let writes = lab.writes();
    let mut ws = lab.ws();
    let added = ws.add_with(&p("A/Bracket.dsn"), no_writes()).unwrap();
    assert_eq!(lab.writes(), writes);
    assert_eq!(std::fs::read(&file).unwrap(), before);
    let number = lab.server.item_fields(&added.item.id).unwrap().part_number.unwrap();
    assert_ne!(number, "ACME-1");
    let text = format!("Part number ACME-1 is another item's, so the server numbered this item {number}.");
    assert!(added.properties.notes.contains(&text), "notes: {:?}", added.properties.notes);
}

#[test]
fn a_taken_part_number_with_an_expression_and_no_design_writes_is_numbered_by_the_server() {
    let lab = Lab::new();
    lab.put("A/First.dsn", json!({"part_number": "ACME-1"}), "first");
    lab.ws().add_with(&p("A/First.dsn"), AddMode::default()).unwrap();
    lab.put("A/Bracket.dsn", json!({"part_number": "ACME-1", "part_number_expression": "'ACME-' + n"}), "body");
    let mut ws = lab.ws();
    let added = ws.add_with(&p("A/Bracket.dsn"), no_writes()).unwrap();
    let number = lab.server.item_fields(&added.item.id).unwrap().part_number.unwrap();
    assert_ne!(number, "ACME-1");
    assert!(added.properties.notes.iter().any(|n| n.contains("Part number ACME-1 is another item's") && n.contains(&number)));
}

#[test]
fn an_assembly_and_its_part_add_with_no_design_writes() {
    let lab = Lab::new();
    lab.put("A/part.dsn", json!({"part_number": "P-1", "description": "Leg"}), "leg");
    let asm = lab.put("A/asm.dsn", json!({"part_number": "ASM-1", "links": ["part.dsn"]}), "asm");
    let asm_before = std::fs::read(&asm).unwrap();
    let part_before = std::fs::read(lab.file("A/part.dsn")).unwrap();
    let mut ws = lab.ws();
    let added = ws.add_with(&p("A/asm.dsn"), no_writes()).unwrap();
    assert_eq!(lab.writes(), 0);
    assert_eq!(std::fs::read(&asm).unwrap(), asm_before);
    assert_eq!(std::fs::read(lab.file("A/part.dsn")).unwrap(), part_before);
    assert!(added.references.added.iter().any(|x| x.as_str() == "A/part.dsn"));
    let part = lab.server.find(&p("A/part.dsn")).unwrap().unwrap();
    assert_eq!(lab.server.item_fields(&part.id).unwrap().part_number.as_deref(), Some("P-1"));
    assert_eq!(ws.state().get(&p("A/part.dsn")).unwrap().design, DesignRecord::Unstamped);
}

#[test]
fn an_import_adds_a_new_file() {
    let lab = Lab::new();
    lab.put("A/New.dsn", json!({"part_number": "N-1"}), "new");
    let mut ws = lab.ws();
    let done = ws.import_file(&p("A/New.dsn"), no_writes()).unwrap();
    assert!(matches!(done, Imported::Added(_)), "{done:?}");
    assert!(lab.server.find(&p("A/New.dsn")).unwrap().is_some());
}

#[test]
fn an_import_records_a_file_the_pdm_has_with_the_same_bytes() {
    let lab = Lab::new();
    let bytes = design(json!({"part_number": "R-1"}), "same");
    let item = lab.server_item("A/Same.dsn", &bytes);
    let file = lab.put_bytes("A/Same.dsn", &bytes);
    let mut ws = lab.ws();
    let done = ws.import_file(&p("A/Same.dsn"), no_writes()).unwrap();
    match done {
        Imported::Recorded { item: id, number } => {
            assert_eq!(id, item.id);
            assert_eq!(number, 1);
        }
        other => panic!("not recorded: {other:?}"),
    }
    assert!(ws.state().get(&p("A/Same.dsn")).is_some());
    assert!(std::fs::metadata(&file).unwrap().permissions().readonly());
    let now = lab.server.find(&p("A/Same.dsn")).unwrap().unwrap();
    assert_eq!(now.id, item.id);
    assert_eq!(now.current.number, 1);
    // A second import of the file has a record now, so it is a skip.
    let again = ws.import_file(&p("A/Same.dsn"), no_writes()).unwrap();
    assert!(matches!(again, Imported::Skipped(ref why) if why.contains("in the PDM as version 1")), "{again:?}");
}

#[test]
fn an_import_skips_a_file_in_the_pdm_with_other_bytes() {
    let lab = Lab::new();
    let item = lab.server_item("A/Other.dsn", &design(json!({}), "server"));
    let file = lab.put_bytes("A/Other.dsn", &design(json!({}), "local"));
    let before = std::fs::read(&file).unwrap();
    let mut ws = lab.ws();
    let done = ws.import_file(&p("A/Other.dsn"), no_writes()).unwrap();
    assert!(matches!(done, Imported::Skipped(ref why) if why.contains("other bytes")), "{done:?}");
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(ws.state().get(&p("A/Other.dsn")).is_none());
    assert_eq!(lab.server.find(&p("A/Other.dsn")).unwrap().unwrap().current.number, item.current.number);
}

#[test]
fn an_import_refuses_a_file_that_is_not_on_this_computer() {
    let lab = Lab::new();
    let mut ws = lab.ws();
    let done = ws.import_file(&p("A/Missing.dsn"), no_writes()).unwrap();
    assert!(matches!(done, Imported::Refused(_)), "{done:?}");
    assert!(lab.server.find(&p("A/Missing.dsn")).unwrap().is_none());
}

#[test]
fn an_import_skips_a_file_that_an_earlier_add_added_as_a_link() {
    let lab = Lab::new();
    lab.put("A/part.dsn", json!({"part_number": "P-2"}), "leg");
    lab.put("A/asm.dsn", json!({"part_number": "ASM-2", "links": ["part.dsn"]}), "asm");
    let mut ws = lab.ws();
    let asm = ws.import_file(&p("A/asm.dsn"), no_writes()).unwrap();
    assert!(matches!(asm, Imported::Added(_)), "{asm:?}");
    let part = ws.import_file(&p("A/part.dsn"), no_writes()).unwrap();
    assert!(matches!(part, Imported::Skipped(_)), "{part:?}");
}
