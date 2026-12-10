//! The design property step through the workspace flows, with a fake design type (`.dsn`): its
//! first line is the design's metadata as JSON, then the body. A check-out pulls the server's
//! changed values into the design, an undo or a get latest keeps what waits, a design open in its
//! program waits, a value that is not text or too long is not copied, and with the step off nothing
//! is read or written.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::props::{DesignProperties, DesignValues, SYNCED, Step};
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::{LocalState, Renewal, Workspace};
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

struct Fake {
    writes: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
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
        let part_number_expression = meta.get("part_number").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
        Ok(DesignValues { values, part_number_expression })
    }

    fn write(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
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
            path,
            id: item.id,
        }
    }

    /// This computer's workspace, with the design property step on.
    fn ws(&self) -> Workspace<'_> {
        let mut ws = Workspace::open(self.root.path(), &self.server, me()).unwrap();
        let fake = Fake { writes: Arc::clone(&self.writes), fail: Arc::clone(&self.fail) };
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
    assert_eq!(lab.writes(), 1);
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
    // The design has text and the server has none: nothing is written.
    let kept = Lab::new(json!({"author": "Ann"}), "body");
    let mut ws = kept.ws();
    ws.get_latest(&kept.path).unwrap();
    let out = ws.check_out(&kept.path).unwrap();
    assert!(out.properties.pulled.is_empty());
    assert_eq!(kept.writes(), 0);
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
    assert_eq!(clash.writes(), 0);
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
    assert_eq!(lab.writes(), 0);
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
