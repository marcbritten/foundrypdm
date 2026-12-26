//! The design property step through the workspace flows, with a fake design type (`.dsn`): its
//! first line is the design's metadata as JSON, then the body. A check-out pulls the server's
//! changed values into the design, an undo or a get latest keeps what waits, a design open in its
//! program waits, a value that is not text or too long is not copied, and with the step off nothing
//! is read or written.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::props::{Conflict, DesignProperties, DesignValues, SYNCED, Side, Step};
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, ItemFields, MemoryServer, Server, Uses};
use pdm_agent_core::stamp::{DesignStamp, StampRead};
use pdm_agent_core::workspace::{CheckIn, Chooser, Generated, LocalState, PropertyNote, Renewal, Workspace, WorkspaceError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

#[derive(Clone)]
struct Fake {
    writes: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    stamp_fail: Arc<AtomicBool>,
}

impl DesignProperties for Fake {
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

impl Fake {
    /// One write of the design: the values, and the stamp when given. Both kinds of write count.
    fn edit(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("the test write fails".into());
        }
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

impl DesignStamp for Fake {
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
        if self.stamp_fail.load(Ordering::SeqCst) {
            return Err("the test stamp write fails".into());
        }
        self.edit(file, &BTreeMap::new(), Some((key, id)))
    }
}

/// The stamp key the tests use.
const KEY: &str = "com.example.pdm-test";

/// The design id in a design's stamp, when it has one.
fn stamp_in(bytes: &[u8]) -> Option<String> {
    let (meta, _) = split(bytes).ok()?;
    meta.get(KEY)?.get("design")?.as_str().map(str::to_string)
}

fn design(meta: Value, body: &str) -> Vec<u8> {
    format!("{meta}\n{body}").into_bytes()
}

/// The metadata object of a design file on disk.
fn meta_of(file: &Path) -> Value {
    let text = std::fs::read_to_string(file).unwrap();
    serde_json::from_str(text.split('\n').next().unwrap()).unwrap()
}

/// Says the `.dsn` file is open in a program while `open` is set, and nothing is open otherwise.
struct Open(Arc<AtomicBool>);

impl LockConvention for Open {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_extension("lock")
    }
    fn document_for(&self, _: &Path) -> Option<PathBuf> {
        None
    }
    fn read(&self, _: &Path) -> LockState {
        if self.0.load(Ordering::SeqCst) {
            LockState::Held(LockInfo {
                user: "u".into(),
                host: "h".into(),
                app: "Designer".into(),
                opened: now_secs(),
                refreshed: now_secs(),
                stale_after: 180,
                pid: None,
            })
        } else {
            LockState::Absent
        }
    }
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

fn me() -> Holder {
    Holder { user: "designer".into(), host: "PC1".into() }
}

/// One design item on a server, made by another computer, and this computer's empty root.
struct Lab {
    root: tempfile::TempDir,
    server: MemoryServer,
    writes: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
    fail: Arc<AtomicBool>,
    stamp_fail: Arc<AtomicBool>,
    path: ProjectPath,
    id: String,
}

impl Lab {
    fn new(meta: Value, body: &str) -> Lab {
        let server = MemoryServer::new();
        let other = Holder { user: "designer".into(), host: "PC2".into() };
        let path = p("A/Bracket.dsn");
        let item = server.add(&path, &design(meta, body), &other, &[]).unwrap();
        Lab {
            root: tempfile::tempdir().unwrap(),
            server,
            writes: Arc::new(AtomicUsize::new(0)),
            open: Arc::new(AtomicBool::new(false)),
            fail: Arc::new(AtomicBool::new(false)),
            stamp_fail: Arc::new(AtomicBool::new(false)),
            path,
            id: item.id,
        }
    }

    /// This root and an empty server: nothing is in the PDM yet, at `A/New.dsn`.
    fn blank() -> Lab {
        Lab {
            root: tempfile::tempdir().unwrap(),
            server: MemoryServer::new(),
            writes: Arc::new(AtomicUsize::new(0)),
            open: Arc::new(AtomicBool::new(false)),
            fail: Arc::new(AtomicBool::new(false)),
            stamp_fail: Arc::new(AtomicBool::new(false)),
            path: p("A/New.dsn"),
            id: String::new(),
        }
    }

    /// [`Lab::ws`], with the design stamp on under [`KEY`].
    fn ws_stamped(&self) -> Workspace<'_> {
        let mut ws = self.ws();
        let stamp: Arc<dyn DesignStamp> = Arc::new(Fake { writes: Arc::clone(&self.writes), fail: Arc::clone(&self.fail), stamp_fail: Arc::clone(&self.stamp_fail) });
        ws.set_design_stamp(Some(KEY.into()), vec![stamp]);
        ws
    }

    /// This computer's workspace, with the design property step on.
    fn ws(&self) -> Workspace<'_> {
        let mut ws = Workspace::open(self.root.path(), &self.server, me()).unwrap();
        let fake = Fake { writes: Arc::clone(&self.writes), fail: Arc::clone(&self.fail), stamp_fail: Arc::clone(&self.stamp_fail) };
        ws.set_design_properties(vec![Arc::new(fake)]);
        ws.set_lock_conventions(vec![Arc::new(Open(Arc::clone(&self.open)))]);
        ws
    }

    /// This computer's workspace with the design property step off.
    fn plain_ws(&self, root: &Path) -> Workspace<'_> {
        Workspace::open(root, &self.server, me()).unwrap()
    }

    /// Sets one server property of the item.
    fn set(&self, key: &str, text: &str) {
        self.server.set_property(&self.id, key, &json!(text)).unwrap();
    }

    fn file(&self) -> PathBuf {
        self.path.to_local(self.root.path())
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

#[test]
fn a_check_out_writes_the_servers_changed_values() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");

    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pulled, vec!["material".to_string()]);
    let meta = meta_of(&lab.file());
    assert_eq!(meta["material"], "Maple");
    assert_eq!(meta["author"], "Ann");
    assert_eq!(lab.writes(), 2, "the pull, then the number the design did not have");
    assert!(!ws.has_local_edits(&lab.path).unwrap());
    let status = ws.status().unwrap();
    assert_eq!(status[0].local, LocalState::Changed);
}

#[test]
fn an_undo_after_a_pull_puts_the_version_back() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    let version_one = std::fs::read(lab.file()).unwrap();
    lab.set("material", "Maple");
    ws.check_out(&lab.path).unwrap();

    assert_eq!(ws.undo_check_out(&lab.path, false).unwrap(), None);
    assert_eq!(std::fs::read(lab.file()).unwrap(), version_one);
    assert!(std::fs::metadata(lab.file()).unwrap().permissions().readonly());

    let again = ws.check_out(&lab.path).unwrap();
    assert_eq!(again.properties.pulled, vec!["material".to_string()]);
    assert_eq!(meta_of(&lab.file())["material"], "Maple");
}

#[test]
fn a_design_open_in_its_program_waits() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    let before = std::fs::read(lab.file()).unwrap();
    lab.open.store(true, Ordering::SeqCst);

    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pull_waits, vec!["material".to_string()]);
    assert_eq!(lab.writes(), 0);
    assert_eq!(std::fs::read(lab.file()).unwrap(), before);
    let status = ws.status().unwrap();
    assert_eq!(status[0].properties_to_write, vec!["material".to_string()]);
}

#[test]
fn a_check_out_ended_on_the_server_puts_the_version_back() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    ws.check_out(&lab.path).unwrap();

    lab.server.drop_lease(&lab.id);
    let renewals = ws.renew_leases();
    assert_eq!(renewals, vec![Renewal::Ended(lab.path.clone())]);
    let current = lab.server.item(&lab.id).unwrap().current;
    assert_eq!(std::fs::read(lab.file()).unwrap(), lab.server.download(&current.id).unwrap());
    assert!(!ws.state().get(&lab.path).unwrap().checked_out);
}

#[test]
fn with_no_agreement_only_an_empty_side_takes_the_other() {
    // The design has text and the server has none: no value is written, but the number is.
    let kept = Lab::new(json!({"author": "Ann"}), "body");
    let mut ws = kept.ws();
    ws.get_latest(&kept.path).unwrap();
    let out = ws.check_out(&kept.path).unwrap();
    assert!(out.properties.pulled.is_empty());
    assert_eq!(kept.writes(), 1, "only the number: the design has no part number");
    assert_eq!(meta_of(&kept.file())["author"], "Ann");
    drop(ws);

    // The design is empty and the server has text: the server's text is pulled.
    let pulled = Lab::new(json!({}), "body");
    pulled.set("material", "Oak");
    let mut ws = pulled.ws();
    ws.get_latest(&pulled.path).unwrap();
    let out = ws.check_out(&pulled.path).unwrap();
    assert_eq!(out.properties.pulled, vec!["material".to_string()]);
    assert_eq!(meta_of(&pulled.file())["material"], "Oak");
    drop(ws);

    // Both sides have different text and no agreement: a conflict, and nothing is written.
    let clash = Lab::new(json!({"material": "Ash"}), "body");
    clash.set("material", "Oak");
    let mut ws = clash.ws();
    ws.get_latest(&clash.path).unwrap();
    let out = ws.check_out(&clash.path).unwrap();
    assert_eq!(out.properties.conflicts, vec!["material".to_string()]);
    assert_eq!(clash.writes(), 1, "only the number: the design has no part number");
    assert_eq!(meta_of(&clash.file())["material"], "Ash");
}

#[test]
fn get_latest_writes_nothing_and_keeps_what_waits() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");

    ws.get_latest(&lab.path).unwrap();
    assert_eq!(lab.writes(), 0);
    let status = ws.status().unwrap();
    assert_eq!(status[0].properties_to_write, vec!["material".to_string()]);
}

#[test]
fn a_value_that_is_not_text_or_too_long_is_not_copied() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    lab.server.set_property(&lab.id, "material", &json!({"a": 1})).unwrap();
    lab.set("finish", &"x".repeat(5000));
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();

    let out = ws.check_out(&lab.path).unwrap();
    let skipped: Vec<&str> = out.properties.skipped.iter().map(|(k, _)| k.as_str()).collect();
    assert!(skipped.contains(&"material"), "{skipped:?}");
    assert!(skipped.contains(&"finish"), "{skipped:?}");
    assert_eq!(lab.writes(), 1, "only the number: the design has no part number");
}

#[test]
fn the_view_shows_both_sides() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");

    let view = ws.properties_view(&lab.path).unwrap();
    assert!(view.on);
    let material = view.keys.iter().find(|k| k.key == "material").unwrap();
    assert_eq!(material.design.as_deref(), Some("Oak"));
    assert_eq!(material.server.as_deref(), Some("Maple"));
    assert_eq!(material.agreed.as_deref(), Some("Oak"));
    assert_eq!(material.step, Some(Step::Pull));
    assert!(view.item_part_number.as_deref().is_some_and(|n| n.starts_with("PN-")));
    drop(ws);

    // With the step off, the view is off and nothing is read.
    let root = tempfile::tempdir().unwrap();
    let mut plain = lab.plain_ws(root.path());
    plain.get_latest(&lab.path).unwrap();
    let off = plain.properties_view(&lab.path).unwrap();
    assert!(!off.on);
    assert!(off.keys.is_empty());
}

#[test]
fn an_edit_then_a_discard_after_a_pull_pulls_again() {
    let lab = Lab::new(json!({"material": "Oak", "author": "Ann"}), "body");
    lab.set("material", "Oak");
    lab.set("author", "Ann");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    ws.check_out(&lab.path).unwrap();

    // The user keeps Maple in the design and writes a new body.
    std::fs::write(lab.file(), design(json!({"material": "Maple", "author": "Ann"}), "my edit")).unwrap();
    assert!(ws.has_local_edits(&lab.path).unwrap());
    let kept = ws.undo_check_out(&lab.path, true).unwrap();
    assert!(kept.is_some(), "the edit was kept");
    let view = ws.properties_view(&lab.path).unwrap();
    let material = view.keys.iter().find(|k| k.key == "material").unwrap();
    assert_eq!(material.step, Some(Step::Pull));

    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pulled, vec!["material".to_string()]);
    assert_eq!(meta_of(&lab.file())["material"], "Maple");
}

#[test]
fn with_the_step_off_nothing_is_read_or_written() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    let root = tempfile::tempdir().unwrap();
    let mut plain = lab.plain_ws(root.path());
    plain.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");

    let out = plain.check_out(&lab.path).unwrap();
    assert!(out.properties.is_empty());
    assert_eq!(lab.writes(), 0);
    assert_eq!(meta_of(&lab.path.to_local(root.path()))["material"], "Oak");
}

/// A design file on this computer, not yet in the PDM, with `meta`.
fn new_design(meta: Value) -> Lab {
    let lab = Lab::blank();
    let file = lab.file();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, design(meta, "body")).unwrap();
    lab
}

/// Another computer's item at `path`, with this part number (`None`: the server numbers it).
fn other_item(lab: &Lab, path: &str, number: Option<&str>) {
    let other = Holder { user: "designer".into(), host: "PC2".into() };
    let fields = ItemFields { part_number: number.map(str::to_string), description: None };
    let mut first = |_: &str| Ok::<Vec<u8>, String>(design(json!({}), "other"));
    lab.server.add_numbered(&p(path), &other, &Uses::default(), &fields, &mut first).unwrap();
}

/// The check-in of a workspace with no connectors: nothing is open, and the user confirms the file is saved.
fn check_in_plain(ws: &mut Workspace<'_>, path: &ProjectPath, choose: &mut Chooser<'_>) -> Result<pdm_agent_core::workspace::CheckedIn, WorkspaceError> {
    let mut reg = Registry::new(Vec::new());
    ws.check_in_choosing(path, &mut reg, &mut |_: &Path, _: &str| true, false, choose)
}

#[test]
fn an_add_sends_the_part_number_description_and_properties() {
    let lab = new_design(json!({"part_number": "ACME-1", "description": "Bracket", "material": "Oak"}));
    let mut ws = lab.ws_stamped();
    let (item, note) = ws.add_with_note(&lab.path).unwrap();

    let fields = lab.server.item_fields(&item.id).unwrap();
    assert_eq!(fields.part_number.as_deref(), Some("ACME-1"));
    assert_eq!(fields.description.as_deref(), Some("Bracket"));
    assert_eq!(lab.server.properties(&item.id).unwrap()["material"], "Oak");
    assert_eq!(lab.writes(), 1);
    let v1 = lab.server.download(&item.current.id).unwrap();
    assert!(stamp_in(&v1).is_some());
    assert_eq!(stamp_in(&v1), stamp_in(&std::fs::read(lab.file()).unwrap()));
    assert!(ws.status().unwrap()[0].properties_to_send.is_empty());
    assert!(note.pushed.contains(&"material".to_string()), "{note:?}");
}

#[test]
fn an_add_with_no_part_number_writes_the_servers_number_into_version_1() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut ws = lab.ws_stamped();
    let (item, _) = ws.add_with_note(&lab.path).unwrap();

    // The stamp, then the server's number.
    assert_eq!(lab.writes(), 2);
    let number = lab.server.item_fields(&item.id).unwrap().part_number.unwrap();
    assert!(number.starts_with("PN-"), "{number}");
    let v1 = lab.server.download(&item.current.id).unwrap();
    assert_eq!(split(&v1).unwrap().0["part_number"], json!(number));
    assert!(stamp_in(&v1).is_some());
}

#[test]
fn a_taken_part_number_gets_the_servers_number() {
    let lab = new_design(json!({"part_number": "ACME-1"}));
    other_item(&lab, "A/Other.dsn", Some("ACME-1"));
    let mut ws = lab.ws();
    let (item, note) = ws.add_with_note(&lab.path).unwrap();

    let number = lab.server.item_fields(&item.id).unwrap().part_number.unwrap();
    assert!(number.starts_with("PN-"), "{number}");
    assert_eq!(meta_of(&lab.file())["part_number"], json!(number));
    assert!(note.notes.iter().any(|n| n.contains("ACME-1")), "{note:?}");
}

#[test]
fn a_taken_part_number_with_an_expression_stops_the_add() {
    let lab = new_design(json!({"part_number": "ACME-1", "part_number_expression": "'ACME-' + n"}));
    other_item(&lab, "A/Other.dsn", Some("ACME-1"));
    let mut ws = lab.ws();
    let err = ws.add_with_note(&lab.path).err().unwrap();

    assert!(matches!(&err, WorkspaceError::PartNumberTaken { number, .. } if number == "ACME-1"), "{err:?}");
    assert!(lab.server.find(&lab.path).unwrap().is_none());
    assert_eq!(lab.writes(), 0);
}

#[test]
fn an_expression_is_never_overwritten() {
    let lab = new_design(json!({"part_number": "ACME-9", "part_number_expression": "x"}));
    let mut ws = lab.ws();
    let (item, _) = ws.add_with_note(&lab.path).unwrap();
    assert_eq!(lab.server.item_fields(&item.id).unwrap().part_number.as_deref(), Some("ACME-9"));
    drop(ws);

    let lab2 = new_design(json!({"part_number_expression": "x"}));
    let mut ws2 = lab2.ws();
    let (item2, _) = ws2.add_with_note(&lab2.path).unwrap();
    let number = lab2.server.item_fields(&item2.id).unwrap().part_number.unwrap();
    assert!(number.starts_with("PN-"), "{number}");
    assert_eq!(lab2.writes(), 0);
    assert!(meta_of(&lab2.file()).get("part_number").is_none());
}

#[test]
fn a_check_in_sends_the_designs_changes() {
    let lab = Lab::new(json!({"material": "Oak", "finish": "Matt", "description": "Bracket"}), "body");
    lab.set("material", "Oak");
    lab.set("finish", "Matt");
    lab.server.set_description(&lab.id, "Bracket").unwrap();
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();
    std::fs::write(lab.file(), design(json!({"material": "Oak", "finish": "Oil", "description": "Bracket, left"}), "body")).unwrap();

    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert!(out.properties.pushed.contains(&"finish".to_string()), "{:?}", out.properties);
    assert!(out.properties.pushed.contains(&"description".to_string()), "{:?}", out.properties);
    assert_eq!(lab.server.properties(&lab.id).unwrap()["finish"], "Oil");
    assert_eq!(lab.server.item_fields(&lab.id).unwrap().description.as_deref(), Some("Bracket, left"));
}

/// A checked-out design whose material is agreed "Oak", then "Ash" in the design and "Maple" on the server.
fn clash(lab: &Lab) -> Workspace<'_> {
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();
    std::fs::write(lab.file(), design(json!({"material": "Ash"}), "body")).unwrap();
    lab.set("material", "Maple");
    ws
}

#[test]
fn a_conflict_stops_the_check_in_until_the_user_chooses() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    let mut ws = clash(&lab);
    let version_before = lab.server.item(&lab.id).unwrap().current.number;

    let stop = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).err().unwrap();
    let WorkspaceError::PropertyConflict { conflicts, .. } = stop else { panic!("expected a property conflict") };
    assert_eq!(conflicts, vec![Conflict { key: "material".into(), design: "Ash".into(), server: "Maple".into() }]);
    assert_eq!(lab.server.item(&lab.id).unwrap().current.number, version_before);
    assert!(ws.state().get(&lab.path).unwrap().checked_out);

    let keep_design = BTreeMap::from([("material".to_string(), Side::Design)]);
    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| Some(keep_design.clone())).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert_eq!(lab.server.properties(&lab.id).unwrap()["material"], "Ash");

    // The same clash, kept on the server's side: the new version holds the server's text.
    let lab2 = Lab::new(json!({"material": "Oak"}), "body");
    let mut ws2 = clash(&lab2);
    let keep_server = BTreeMap::from([("material".to_string(), Side::Server)]);
    let out = check_in_plain(&mut ws2, &lab2.path, &mut |_, _| Some(keep_server.clone())).unwrap();
    let CheckIn::NewVersion(v) = out.result else { panic!("expected a new version") };
    assert_eq!(split(&lab2.server.download(&v.id).unwrap()).unwrap().0["material"], "Maple");
}

#[test]
fn a_chooser_that_leaves_a_key_out_stops_the_check_in() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    let mut ws = clash(&lab);

    let left_out = check_in_plain(&mut ws, &lab.path, &mut |_, _| Some(BTreeMap::new())).err().unwrap();
    assert!(matches!(left_out, WorkspaceError::PropertyConflict { .. }), "{left_out:?}");
    let refused = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).err().unwrap();
    assert!(matches!(refused, WorkspaceError::PropertyConflict { .. }), "{refused:?}");
    assert_eq!(lab.server.properties(&lab.id).unwrap().get("material"), Some(&json!("Maple")));
    assert_eq!(meta_of(&lab.file())["material"], "Ash");
}

/// A checked-out design with finish "Matt", changed to "Oil" in the design, with the server
/// refusing property writes. The check-in succeeds and the push waits.
fn waiting_push(lab: &Lab) -> Workspace<'_> {
    lab.set("finish", "Matt");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();
    std::fs::write(lab.file(), design(json!({"finish": "Oil"}), "body")).unwrap();
    lab.server.refuse_property_writes(true);
    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert_eq!(out.properties.push_waits, vec!["finish".to_string()]);
    ws
}

#[test]
fn a_failed_push_waits_and_goes_later() {
    let lab = Lab::new(json!({"finish": "Matt"}), "body");
    let mut ws = waiting_push(&lab);
    assert_eq!(ws.status().unwrap()[0].properties_to_send, vec!["finish".to_string()]);

    lab.server.refuse_property_writes(false);
    let sent = ws.send_waiting_properties().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.pushed, vec!["finish".to_string()]);
    assert_eq!(lab.server.properties(&lab.id).unwrap()["finish"], "Oil");
    assert!(ws.status().unwrap()[0].properties_to_send.is_empty());
}

#[test]
fn a_waiting_push_is_not_sent_over_a_newer_server_value() {
    let lab = Lab::new(json!({"finish": "Matt"}), "body");
    let mut ws = waiting_push(&lab);

    lab.server.refuse_property_writes(false);
    lab.set("finish", "Wax");
    let sent = ws.send_waiting_properties().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.conflicts, vec!["finish".to_string()]);
    assert_eq!(lab.server.properties(&lab.id).unwrap()["finish"], "Wax");
    assert_eq!(ws.status().unwrap()[0].properties_to_send, vec!["finish".to_string()]);
}

#[test]
fn a_waiting_push_is_not_pulled_back() {
    let lab = Lab::new(json!({"finish": "Matt"}), "body");
    let mut ws = waiting_push(&lab);

    let out = ws.check_out(&lab.path).unwrap();
    assert!(out.properties.pulled.is_empty(), "{:?}", out.properties);
    assert_eq!(meta_of(&lab.file())["finish"], "Oil");
    assert_eq!(ws.status().unwrap()[0].properties_to_send, vec!["finish".to_string()]);
}

#[test]
fn an_empty_value_removes_on_both_sides() {
    let lab = Lab::new(json!({"material": "Oak", "finish": "Matt"}), "body");
    lab.set("material", "Oak");
    lab.set("finish", "Matt");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();

    std::fs::write(lab.file(), design(json!({"finish": "Matt"}), "body")).unwrap();
    check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert_eq!(lab.server.properties(&lab.id).unwrap()["material"], "");

    lab.set("finish", "");
    ws.check_out(&lab.path).unwrap();
    assert!(meta_of(&lab.file()).get("finish").is_none());
}

/// A design checked out while the server's material changes to "Maple" and the design is open
/// in its program: the pull waits.
fn waiting_pull(lab: &Lab) -> Workspace<'_> {
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    lab.open.store(true, Ordering::SeqCst);
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pull_waits, vec!["material".to_string()]);
    lab.open.store(false, Ordering::SeqCst);
    ws
}

#[test]
fn a_waiting_pull_is_written_at_check_in() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    let mut ws = waiting_pull(&lab);
    std::fs::write(lab.file(), design(json!({"material": "Oak"}), "new body")).unwrap();

    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    let CheckIn::NewVersion(v) = out.result else { panic!("expected a new version") };
    assert_eq!(split(&lab.server.download(&v.id).unwrap()).unwrap().0["material"], "Maple");
    assert_eq!(out.properties.pulled, vec!["material".to_string()]);
}

#[test]
fn an_unchanged_check_in_with_a_waiting_pull_makes_a_new_version() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    let mut ws = waiting_pull(&lab);

    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    let CheckIn::NewVersion(v) = out.result else { panic!("expected a new version") };
    assert_eq!(split(&lab.server.download(&v.id).unwrap()).unwrap().0["material"], "Maple");
}

#[test]
fn a_newer_version_from_elsewhere_goes_to_the_server() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();

    // Another computer checks in version 2, with Teak in its design.
    let other = Holder { user: "designer".into(), host: "PC2".into() };
    let current = lab.server.item(&lab.id).unwrap().current;
    lab.server.check_out(&lab.id, &other).unwrap();
    lab.server.check_in(&lab.id, &current.id, &design(json!({"material": "Teak"}), "body"), &other, &[], false).unwrap();

    ws.get_latest(&lab.path).unwrap();
    let view = ws.properties_view(&lab.path).unwrap();
    let material = view.keys.iter().find(|k| k.key == "material").unwrap();
    assert_eq!(material.step, Some(Step::Push));

    let out = ws.check_out(&lab.path).unwrap();
    assert!(out.properties.pulled.is_empty());
    assert_eq!(lab.writes(), 1, "only the number: the design has no part number");

    std::fs::write(lab.file(), design(json!({"material": "Teak"}), "mine")).unwrap();
    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert_eq!(lab.server.properties(&lab.id).unwrap()["material"], "Teak");
}

#[test]
fn a_generated_part_sends_its_values_and_never_takes_the_servers() {
    let lab = Lab::blank();
    let mut ws = lab.ws();
    let first = design(json!({"part_number": "P-1", "description": "Leg", "material": "Oak"}), "leg");
    let Generated::Added(item) = ws.put_generated(&lab.path, &first, &[]).unwrap() else { panic!("expected an add") };

    let fields = lab.server.item_fields(&item.id).unwrap();
    assert_eq!(fields.part_number.as_deref(), Some("P-1"));
    assert_eq!(fields.description.as_deref(), Some("Leg"));
    assert_eq!(lab.server.properties(&item.id).unwrap()["material"], "Oak");

    lab.server.set_property(&item.id, "material", &json!("Maple")).unwrap();
    let second = design(json!({"material": "Oak", "finish": "Oil"}), "leg two");
    let Generated::NewVersion(v) = ws.put_generated(&lab.path, &second, &[]).unwrap() else { panic!("expected a new version") };
    assert_eq!(lab.server.download(&v.id).unwrap(), second);
    assert_eq!(lab.server.properties(&item.id).unwrap()["finish"], "Oil");
    assert_eq!(lab.server.properties(&item.id).unwrap()["material"], "Maple");
}

#[test]
fn a_part_number_that_differs_is_reported_at_check_in() {
    let lab = new_design(json!({"part_number": "ACME-1"}));
    let mut ws = lab.ws();
    ws.add_with_note(&lab.path).unwrap();
    let id = lab.server.find(&lab.path).unwrap().unwrap().id;
    ws.check_out(&lab.path).unwrap();
    std::fs::write(lab.file(), design(json!({"part_number": "ACME-2"}), "body2")).unwrap();

    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert!(out.properties.notes.iter().any(|n| n.contains("ACME-2") && n.contains("ACME-1")), "{:?}", out.properties);
    assert_eq!(lab.server.item_fields(&id).unwrap().part_number.as_deref(), Some("ACME-1"));
}

#[test]
fn another_design_is_refused_before_any_property_question() {
    let lab = new_design(json!({"material": "Oak"}));
    let mut ws = lab.ws_stamped();
    ws.add_with_note(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();
    let id = lab.server.find(&lab.path).unwrap().unwrap().id;
    lab.server.set_property(&id, "material", &json!("Maple")).unwrap();
    std::fs::write(lab.file(), design(json!({"material": "Ash", KEY: {"design": "another-design-id"}}), "other body")).unwrap();
    let writes = lab.writes();

    let mut asked = false;
    let err = check_in_plain(&mut ws, &lab.path, &mut |_, _| {
        asked = true;
        None
    })
    .err()
    .unwrap();
    assert!(matches!(err, WorkspaceError::OtherDesign { .. }), "{err}");
    assert!(!asked);
    assert_eq!(lab.writes(), writes);
    assert_eq!(meta_of(&lab.file())["material"], "Ash");
}

#[test]
fn a_failed_write_at_check_out_waits() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    let before = std::fs::read(lab.file()).unwrap();

    lab.fail.store(true, Ordering::SeqCst);
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pull_waits, vec!["material".to_string()]);
    assert!(out.properties.notes.iter().any(|n| n.contains("the test write fails")), "{:?}", out.properties);
    assert_eq!(std::fs::read(lab.file()).unwrap(), before);

    lab.fail.store(false, Ordering::SeqCst);
    let done = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert_eq!(done.properties.pulled, vec!["material".to_string()]);
    assert_eq!(meta_of(&lab.file())["material"], "Maple");
}

#[test]
fn a_failed_number_write_still_adds() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut ws = lab.ws();
    lab.fail.store(true, Ordering::SeqCst);
    let (item, note) = ws.add_with_note(&lab.path).unwrap();

    let number = lab.server.item_fields(&item.id).unwrap().part_number.unwrap();
    assert!(number.starts_with("PN-"), "{number}");
    assert!(note.notes.iter().any(|n| n.contains("could not write it into the design")), "{note:?}");
    assert!(split(&std::fs::read(lab.file()).unwrap()).unwrap().0.get("part_number").is_none());
    let v1 = lab.server.download(&item.current.id).unwrap();
    assert!(split(&v1).unwrap().0.get("part_number").is_none());
}

#[test]
fn a_failed_write_at_add_adds_nothing_new() {
    let lab = new_design(json!({"description": "Plate"}));
    let before = std::fs::read(lab.file()).unwrap();
    let mut ws = lab.ws_stamped();

    lab.fail.store(true, Ordering::SeqCst);
    let err = ws.add_with_note(&lab.path).err().unwrap();
    assert!(err.to_string().contains("the test write fails"), "{err}");
    assert!(lab.server.find(&lab.path).unwrap().is_none());
    assert_eq!(std::fs::read(lab.file()).unwrap(), before);
}

#[test]
fn the_note_says_what_happened() {
    let note = PropertyNote {
        pushed: vec!["a".into()],
        pulled: vec!["b".into()],
        push_waits: vec!["c".into()],
        pull_waits: vec!["d".into()],
        conflicts: vec!["e".into()],
        skipped: vec![("f".into(), "it is not text".into())],
        notes: vec!["g.".into()],
    };
    let lines = note.lines();
    assert_eq!(lines.len(), 7, "{lines:?}");
    assert!(lines[0].starts_with("Wrote the server's values into the design: b."));
    assert!(lines[1].starts_with("Sent the design's values to the server: a."));
    assert!(lines[2].starts_with("The server's values wait to go into the design: d."));
    assert!(lines[3].starts_with("The design's values wait to go to the server: c."));
    assert!(lines[4].starts_with("Changed in the design and on the server: e."));
    assert_eq!(lines[5], "f is not copied: it is not text.");
    assert_eq!(lines[6], "g.");

    let mut joined = PropertyNote { pushed: vec!["x".into()], ..Default::default() };
    joined.absorb(PropertyNote { pushed: vec!["y".into()], notes: vec!["z".into()], ..Default::default() });
    assert_eq!(joined.pushed, vec!["x".to_string(), "y".to_string()]);
    assert_eq!(joined.notes, vec!["z".to_string()]);
}

#[test]
fn a_second_check_out_after_a_pull_is_not_kept_changes() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    lab.set("material", "Maple");
    let first = ws.check_out(&lab.path).unwrap();
    assert_eq!(first.properties.pulled, vec!["material".to_string()]);

    let again = ws.check_out(&lab.path).unwrap();
    assert_eq!(again.kept_changes_from, None);
    assert_eq!(meta_of(&lab.file())["material"], "Maple");
}

#[test]
fn a_server_choice_clears_a_waiting_push() {
    let lab = Lab::new(json!({"finish": "Matt"}), "body");
    let mut ws = waiting_push(&lab);
    lab.server.refuse_property_writes(false);
    lab.set("finish", "Wax");

    // The waiting push and the new server text clash. The design is open, so the server's text
    // that the user keeps has to wait.
    ws.check_out(&lab.path).unwrap();
    lab.open.store(true, Ordering::SeqCst);
    let keep_server = BTreeMap::from([("finish".to_string(), Side::Server)]);
    check_in_plain(&mut ws, &lab.path, &mut |_, _| Some(keep_server.clone())).unwrap();
    let status = ws.status().unwrap();
    assert!(status[0].properties_to_send.is_empty(), "the push of the older design text is gone");
    assert_eq!(status[0].properties_to_write, vec!["finish".to_string()]);
    assert_eq!(lab.server.properties(&lab.id).unwrap()["finish"], "Wax");

    // Closed again: the next check-out writes the kept server text, with no question.
    lab.open.store(false, Ordering::SeqCst);
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(out.properties.pulled, vec!["finish".to_string()]);
    assert_eq!(meta_of(&lab.file())["finish"], "Wax");
}

#[test]
fn a_cleared_design_value_is_asked_not_overwritten() {
    // Made before this feature: the two sides differ and never agreed.
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.set("author", "Bob");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    ws.check_out(&lab.path).unwrap();
    assert_eq!(meta_of(&lab.file())["author"], "Ann", "a conflict writes nothing at check-out");

    // The user clears the author: the check-in asks, and never writes the server's text.
    std::fs::write(lab.file(), design(json!({}), "body, edited")).unwrap();
    let stop = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).err().unwrap();
    let WorkspaceError::PropertyConflict { conflicts, .. } = stop else { panic!("expected a property conflict") };
    assert_eq!(conflicts, vec![Conflict { key: "author".into(), design: String::new(), server: "Bob".into() }]);
    assert_eq!(lab.writes(), 1, "only the number: the design has no part number");
}

#[test]
fn a_design_whose_properties_dont_read_is_added_without_them() {
    let lab = Lab::blank();
    let file = lab.file();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"not a metadata line\nbody").unwrap();
    let mut ws = lab.ws();
    let (item, note) = ws.add_with_note(&lab.path).unwrap();
    assert!(note.notes.iter().any(|n| n.contains("don't read")), "{note:?}");
    assert_eq!(lab.server.find(&lab.path).unwrap().map(|i| i.id), Some(item.id));
    assert_eq!(lab.writes(), 0);
}

#[test]
fn a_conflict_at_get_latest_is_not_a_value_that_waits() {
    let lab = Lab::new(json!({"material": "Ash"}), "body");
    lab.set("material", "Oak");
    let mut ws = lab.ws();
    ws.get_latest(&lab.path).unwrap();
    assert!(ws.status().unwrap()[0].properties_to_write.is_empty());
}

/// Makes this root's state file look as an agent of state format 2 left it: no property records.
fn as_format_2(lab: &Lab) {
    let file = lab.root.path().join(".pdm-agent").join("state.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    v["format"] = json!(2);
    for (_, f) in v["files"].as_object_mut().unwrap() {
        f.as_object_mut().unwrap().remove("properties");
    }
    std::fs::write(&file, v.to_string()).unwrap();
}

#[test]
fn a_format_2_check_out_keeps_a_cleared_key_as_a_conflict() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    // The user clears the author, and the portal sets another one.
    std::fs::write(lab.file(), design(json!({}), "body changed")).unwrap();
    lab.set("author", "Bob");

    let mut ws = lab.ws();
    let asked = AtomicBool::new(false);
    let err = check_in_plain(&mut ws, &lab.path, &mut |_, _| {
        asked.store(true, Ordering::SeqCst);
        None
    })
    .unwrap_err();
    match &err {
        WorkspaceError::PropertyConflict { conflicts, .. } => {
            assert_eq!(conflicts.iter().map(|c| (c.key.as_str(), c.design.as_str(), c.server.as_str())).collect::<Vec<_>>(), vec![("author", "", "Bob")]);
        }
        other => panic!("{other}"),
    }
    assert!(asked.load(Ordering::SeqCst), "the check-in asked");
    assert_eq!(meta_of(&lab.file()).get("author"), None, "the cleared author stays cleared");
    assert_eq!(lab.server.versions(&lab.id).unwrap().len(), 1, "no new version");
}

#[test]
fn a_format_2_check_out_still_takes_a_key_the_user_did_not_touch() {
    let lab = Lab::new(json!({"material": "Oak"}), "body");
    // The server holds the version's material, so only the author differs.
    lab.set("material", "Oak");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({"material": "Oak"}), "body changed")).unwrap();
    lab.set("author", "Bob");

    let mut ws = lab.ws();
    let out = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(out.result, CheckIn::NewVersion(_)));
    assert_eq!(out.properties.pulled, vec!["author".to_string()]);
    assert_eq!(meta_of(&lab.file())["author"], json!("Bob"));
}

#[test]
fn a_format_2_check_out_whose_version_does_not_read_asks_before_a_pull() {
    let lab = Lab::blank();
    let other = Holder { user: "designer".into(), host: "PC2".into() };
    let item = lab.server.add(&lab.path, b"not a design", &other, &[]).unwrap();
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({}), "body")).unwrap();
    lab.server.set_property(&item.id, "author", &json!("Bob")).unwrap();

    let mut ws = lab.ws();
    let err = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap_err();
    match &err {
        WorkspaceError::PropertyConflict { conflicts, .. } => assert_eq!(conflicts.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), vec!["author"]),
        other => panic!("{other}"),
    }
    assert_eq!(meta_of(&lab.file()).get("author"), None);
}

#[test]
fn the_view_of_a_format_2_check_out_shows_a_cleared_key_as_a_conflict() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({}), "body changed")).unwrap();
    lab.set("author", "Bob");

    let view = lab.ws().properties_view(&lab.path).unwrap();
    let author = view.keys.iter().find(|k| k.key == "author").unwrap();
    assert_eq!(author.step, Some(Step::Conflict));
}

#[test]
fn a_second_check_out_of_a_format_2_check_out_keeps_a_cleared_key() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({}), "body changed")).unwrap();
    lab.set("author", "Bob");

    let mut ws = lab.ws();
    let out = ws.check_out(&lab.path).unwrap();
    assert!(out.properties.pulled.is_empty(), "pulled {:?}", out.properties.pulled);
    assert_eq!(meta_of(&lab.file()).get("author"), None, "the cleared author stays cleared");
}

#[test]
fn a_format_2_check_out_does_not_push_over_a_portal_clear() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.set("author", "Ann");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({"author": "Ann"}), "body changed")).unwrap();
    lab.set("author", "");

    let mut ws = lab.ws();
    let r = check_in_plain(&mut ws, &lab.path, &mut |_, _| None);
    assert!(
        matches!(&r, Err(WorkspaceError::PropertyConflict { conflicts, .. }) if conflicts.iter().any(|c| c.key == "author")),
        "no conflict: server author is now {:?}",
        lab.server.properties(&lab.id).unwrap().get("author")
    );
    assert_eq!(lab.server.properties(&lab.id).unwrap().get("author"), Some(&json!("")), "the portal's clear stays");
}

#[test]
fn a_format_2_edit_with_an_unchanged_server_is_sent() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.set("author", "Ann");
    lab.ws().check_out(&lab.path).unwrap();
    as_format_2(&lab);
    std::fs::write(lab.file(), design(json!({"author": "Cy"}), "body changed")).unwrap();

    let mut ws = lab.ws();
    let r = check_in_plain(&mut ws, &lab.path, &mut |_, _| None);
    assert!(r.is_ok(), "{:?}", r.err().map(|e| e.to_string()));
}

#[test]
fn a_new_check_out_of_a_format_2_file_uses_the_normal_rules() {
    let lab = Lab::new(json!({"author": "Ann"}), "body");
    lab.set("author", "");
    lab.ws().get_latest(&lab.path).unwrap();
    as_format_2(&lab);

    let mut ws = lab.ws();
    ws.check_out(&lab.path).unwrap();
    std::fs::write(lab.file(), design(json!({"author": "Ann"}), "body changed")).unwrap();
    let r = check_in_plain(&mut ws, &lab.path, &mut |_, _| None);
    assert!(r.is_ok(), "{:?}", r.err().map(|e| e.to_string()));
    assert_eq!(lab.server.properties(&lab.id).unwrap().get("author"), Some(&json!("Ann")));
}

/// The item's part number in the first version of the server, as the design of `lab` holds it.
fn number_of(lab: &Lab, item: &str) -> String {
    lab.server.item_fields(item).unwrap().part_number.unwrap()
}

#[test]
fn a_first_check_out_writes_the_item_number_into_a_design_added_without_the_step() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut plain = lab.plain_ws(lab.root.path());
    let item = plain.add(&lab.path).unwrap();
    let number = number_of(&lab, &item.id);
    assert!(number.starts_with("PN-"), "{number}");
    assert_eq!(lab.writes(), 0);
    drop(plain);

    let mut ws = lab.ws();
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 1, "one write: the number");
    assert_eq!(meta_of(&lab.file())["part_number"], json!(number));
    assert!(out.properties.notes.iter().any(|n| n.starts_with("The design had no part number.")), "{:?}", out.properties.notes);

    let done = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(done.result, CheckIn::NewVersion(ref v) if v.number == 2), "{:?}", done.result);
    let v2 = lab.server.download(&lab.server.find(&lab.path).unwrap().unwrap().current.id).unwrap();
    assert_eq!(split(&v2).unwrap().0["part_number"], json!(number));
}

#[test]
fn a_part_number_that_follows_an_expression_is_not_written_at_check_out() {
    let lab = Lab::new(json!({"part_number_expression": "'ACME-' + n"}), "body");
    let mut ws = lab.ws();
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 0);
    assert!(meta_of(&lab.file()).get("part_number").is_none());
    assert!(!out.properties.notes.iter().any(|n| n.contains("part number")), "{:?}", out.properties.notes);
}

#[test]
fn a_design_with_its_own_part_number_is_not_written_at_check_out() {
    let lab = Lab::new(json!({"part_number": "ACME-1"}), "body");
    let mut ws = lab.ws();
    ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 0);
    assert_eq!(meta_of(&lab.file())["part_number"], "ACME-1");
}

#[test]
fn a_design_open_at_check_out_gets_no_number_and_the_lease_is_held() {
    let lab = Lab::new(json!({"description": "Plate"}), "body");
    lab.open.store(true, Ordering::SeqCst);
    let mut ws = lab.ws();
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 0, "no write while the design is open");
    assert!(lab.server.find(&lab.path).unwrap().unwrap().lease.is_some(), "the lease is held");
    assert!(out.properties.notes.iter().any(|n| n.starts_with("The design is open (")), "{:?}", out.properties.notes);
}

#[test]
fn an_undo_right_after_the_number_write_puts_the_version_back() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut plain = lab.plain_ws(lab.root.path());
    plain.add(&lab.path).unwrap();
    drop(plain);

    let mut ws = lab.ws();
    ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 1);
    let kept = ws.undo_check_out(&lab.path, false).expect("no local changes error");
    assert_eq!(kept, None, "no recovered copy");
    let v1 = lab.server.download(&lab.server.find(&lab.path).unwrap().unwrap().current.id).unwrap();
    assert_eq!(std::fs::read(lab.file()).unwrap(), v1);
}

#[test]
fn a_first_check_out_writes_the_number_and_the_stamp_and_the_check_in_works() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut plain = lab.plain_ws(lab.root.path());
    let item = plain.add(&lab.path).unwrap();
    let number = number_of(&lab, &item.id);
    drop(plain);

    let mut ws = lab.ws_stamped();
    ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 2, "the number, then the stamp");
    let local = std::fs::read(lab.file()).unwrap();
    assert_eq!(split(&local).unwrap().0["part_number"], json!(number));
    assert!(stamp_in(&local).is_some());

    let done = check_in_plain(&mut ws, &lab.path, &mut |_, _| None).unwrap();
    assert!(matches!(done.result, CheckIn::NewVersion(ref v) if v.number == 2), "{:?}", done.result);
    let v2 = lab.server.download(&lab.server.find(&lab.path).unwrap().unwrap().current.id).unwrap();
    assert_eq!(stamp_in(&v2), stamp_in(&local));
}

#[test]
fn a_failed_stamp_write_after_the_number_write_puts_the_version_back() {
    let lab = new_design(json!({"description": "Plate"}));
    let mut plain = lab.plain_ws(lab.root.path());
    let item = plain.add(&lab.path).unwrap();
    drop(plain);

    lab.stamp_fail.store(true, Ordering::SeqCst);
    let mut ws = lab.ws_stamped();
    let out = ws.check_out(&lab.path).unwrap();
    assert_eq!(lab.writes(), 1, "the number is written, the stamp write fails");
    assert!(out.properties.notes.iter().any(|n| n.starts_with("The agent could not write the PDM stamp")), "{:?}", out.properties.notes);
    assert!(out.properties.notes.iter().any(|n| n.starts_with("The agent put the checked-out version back")), "{:?}", out.properties.notes);

    let v1 = lab.server.download(&item.current.id).unwrap();
    let local = std::fs::read(lab.file()).unwrap();
    assert_eq!(local, v1);
    let rec = ws.state().get(&lab.path).unwrap();
    assert!(rec.properties.pulled_sha.is_none(), "the put-back is not the agent's own pull");
    let fake = Fake { writes: Arc::clone(&lab.writes), fail: Arc::clone(&lab.fail), stamp_fail: Arc::clone(&lab.stamp_fail) };
    let d = DesignProperties::read(&fake, &local).unwrap();
    let expected: BTreeMap<String, String> = SYNCED.iter().filter_map(|k| d.values.get(*k).map(|v| ((*k).to_string(), v.clone()))).collect();
    assert_eq!(rec.properties.placed, Some(expected));
}
