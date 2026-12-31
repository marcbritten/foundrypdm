//! The design property step of the workspace flows ([`crate::props`]): which side changed, the
//! writes into the design, and what the user sees.

use super::{AddMode, Chooser, Item, Result, Workspace, WorkspaceError};
use crate::hash::sha256_bytes;
use crate::paths::ProjectPath;
use crate::props::{self, Agreed, Conflict, DESCRIPTION, DesignProperties, DesignValues, PART_NUMBER, SYNCED, Side, Step};
use crate::server::{ItemFields, ServerError, Uses};
use crate::fsutil::{read_file, set_read_only};
use crate::stamp::DesignStamp;
use crate::store::{LocalFile, PropertyRecord, WaitingPush};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the design property step did for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PropertyNote {
    /// Keys whose design text went to the server.
    pub pushed: Vec<String>,
    /// Keys whose server text went into the design.
    pub pulled: Vec<String>,
    /// Keys whose design text waits to go to the server.
    pub push_waits: Vec<String>,
    /// Keys whose server text waits to go into the design.
    pub pull_waits: Vec<String>,
    /// Keys that changed on both sides: the check-in asks.
    pub conflicts: Vec<String>,
    /// Keys that are not copied, and why.
    pub skipped: Vec<(String, String)>,
    /// Other things the user should know.
    pub notes: Vec<String>,
}

impl PropertyNote {
    pub fn is_empty(&self) -> bool {
        self.pushed.is_empty()
            && self.pulled.is_empty()
            && self.push_waits.is_empty()
            && self.pull_waits.is_empty()
            && self.conflicts.is_empty()
            && self.skipped.is_empty()
            && self.notes.is_empty()
    }

    /// One plain sentence for each thing that happened.
    pub fn lines(&self) -> Vec<String> {
        let keys = |list: &[String]| list.join(", ");
        let mut out = Vec::new();
        if !self.pulled.is_empty() {
            out.push(format!("Wrote the server's values into the design: {}.", keys(&self.pulled)));
        }
        if !self.pushed.is_empty() {
            out.push(format!("Sent the design's values to the server: {}.", keys(&self.pushed)));
        }
        if !self.pull_waits.is_empty() {
            out.push(format!("The server's values wait to go into the design: {}.", keys(&self.pull_waits)));
        }
        if !self.push_waits.is_empty() {
            out.push(format!("The design's values wait to go to the server: {}.", keys(&self.push_waits)));
        }
        if !self.conflicts.is_empty() {
            out.push(format!(
                "Changed in the design and on the server: {}. The check-in asks which value to keep.",
                keys(&self.conflicts)
            ));
        }
        for (key, why) in &self.skipped {
            out.push(format!("{key} is not copied: {why}."));
        }
        out.extend(self.notes.iter().cloned());
        out
    }

    /// Add `other`'s lists to this note's.
    pub fn absorb(&mut self, other: PropertyNote) {
        self.pushed.extend(other.pushed);
        self.pulled.extend(other.pulled);
        self.push_waits.extend(other.push_waits);
        self.pull_waits.extend(other.pull_waits);
        self.conflicts.extend(other.conflicts);
        self.skipped.extend(other.skipped);
        self.notes.extend(other.notes);
    }
}

/// One key in [`PropertiesView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyView {
    pub key: String,
    /// The design's text now ("" for none). `None` when the design does not read.
    pub design: Option<String>,
    /// The server's text now ("" for none). `None` when the server was not read or the key is skipped.
    pub server: Option<String>,
    /// The text that both sides last agreed on.
    pub agreed: Option<String>,
    /// What the next check-out or check-in does with the key. `None` when one side is not known.
    pub step: Option<Step>,
    /// The design text that waits to go to the server.
    pub waiting_push: Option<String>,
    /// The server text that waits to go into the design.
    pub waiting_pull: Option<String>,
    /// Why the key is not copied.
    pub skipped: Option<String>,
}

/// A file's design properties on both sides, for `pdm-agent properties` and `pdm_properties`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropertiesView {
    pub path: ProjectPath,
    /// The step is on for this file type.
    pub on: bool,
    pub keys: Vec<KeyView>,
    pub design_part_number: Option<String>,
    pub item_part_number: Option<String>,
    /// The design's part number follows an expression.
    pub part_number_expression: bool,
    /// What could not be read.
    pub notes: Vec<String>,
}

/// What the server holds for the copied keys.
pub(super) struct ServerSide {
    /// By key of [`SYNCED`]: the server's text ("" for none). A skipped key is absent.
    pub(super) values: BTreeMap<String, String>,
    pub(super) skipped: Vec<(String, String)>,
    pub(super) part_number: Option<String>,
}

/// The keys of [`SYNCED`] in `d` that hold text.
pub(super) fn synced_map(d: &DesignValues) -> BTreeMap<String, String> {
    SYNCED.iter().filter_map(|k| d.values.get(*k).map(|v| ((*k).to_string(), v.clone()))).collect()
}

/// `key`'s text in `m`, "" when absent.
pub(super) fn text_of<'a>(m: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    m.get(key).map(String::as_str).unwrap_or("")
}

/// Where the placed text of a record for the steps came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlacedFrom {
    /// The record has it.
    Record,
    /// A record from state format 2: read from the version that the file came from.
    Version,
    /// A record from state format 2, and that version did not read.
    Unknown,
}

/// One key's step, with the rule for a waiting push: the same text on both sides agrees, an
/// unchanged server takes the design's text, and a changed server is a conflict.
pub(super) fn step_for(rec: &PropertyRecord, key: &str, design: &str, server: &str, version: u32) -> Step {
    if let Some(w) = rec.push.get(key) {
        return if design == server {
            Step::Agree
        } else if server == w.over {
            Step::Push
        } else {
            Step::Conflict
        };
    }
    props::three_way(design, server, rec.placed.as_ref().map(|m| text_of(m, key)), rec.agreed.get(key), version)
}

/// [`step_for`] on a record from [`Workspace::record_for_steps`], where `from` is where its placed
/// text came from.
///
/// A record with the placed text, or a key with an agreed text or a waiting push, takes the rule
/// of [`step_for`] unchanged. For any other key of a format 2 record, the rule depends on `from`.
/// When the version holds the server's text, nobody changed the server since then, so that text
/// is the agreed text. Otherwise the server may have changed, so a push becomes a conflict. With
/// the placed text unknown, a pull becomes a conflict too, so that no edit is lost.
pub(super) fn checked_step(rec: &PropertyRecord, from: PlacedFrom, key: &str, design: &str, server: &str, version: u32) -> Step {
    if from == PlacedFrom::Record || rec.agreed.contains_key(key) || rec.push.contains_key(key) {
        return step_for(rec, key, design, server, version);
    }
    if from == PlacedFrom::Version
        && let Some(placed) = rec.placed.as_ref().map(|m| text_of(m, key))
        && server == placed
    {
        let agreed = Agreed { value: placed.to_string(), version };
        return props::three_way(design, server, Some(placed), Some(&agreed), version);
    }
    match step_for(rec, key, design, server, version) {
        Step::Push => Step::Conflict,
        Step::Pull if from == PlacedFrom::Unknown => Step::Conflict,
        step => step,
    }
}

/// The design property step of one check-in, made before the upload.
#[derive(Default)]
pub(super) struct CheckInPlan {
    /// The step ran: the design and the server were read.
    on: bool,
    /// The file's bytes after the agent wrote the server's text into it.
    pub(super) bytes: Option<Vec<u8>>,
    /// Keys to send after the upload: (design text, server text before).
    pushes: BTreeMap<String, (String, String)>,
    /// Keys whose text is the same on both sides after the upload.
    agrees: BTreeMap<String, String>,
    /// Server text that waits to go into the design.
    pull_waits: BTreeMap<String, String>,
    /// Keys where the user kept the server's text but it waits: their design text.
    kept_server: BTreeMap<String, String>,
    design_part_number: Option<String>,
    item_part_number: Option<String>,
    pub(super) note: PropertyNote,
}

impl Workspace<'_> {
    /// Copy design properties with these readers and writers (from `Registry::design_properties`). An empty list turns the step off.
    pub fn set_design_properties(&mut self, readers: Vec<Arc<dyn DesignProperties>>) {
        self.design_props = readers;
    }

    /// The reader and writer for `path`'s type, when its design properties are copied.
    pub(super) fn props_for(&self, path: &ProjectPath) -> Option<Arc<dyn DesignProperties>> {
        let ext = path.file_name().rsplit_once('.')?.1.to_ascii_lowercase();
        self.design_props.iter().find(|p| p.extensions().contains(&ext)).map(Arc::clone)
    }

    /// Whether files like `path` get their design properties copied.
    pub fn copies_properties(&self, path: &ProjectPath) -> bool {
        self.props_for(path).is_some()
    }

    /// The record that the three-way step uses for `lf`, and where its placed text came from. A
    /// record from state format 2 has no placed text. The version that the file came from holds
    /// it, so the agent reads it there. The result is [`PlacedFrom::Unknown`] when that read failed.
    pub(super) fn record_for_steps(&self, lf: &LocalFile, p: &Arc<dyn DesignProperties>) -> (PropertyRecord, PlacedFrom) {
        let mut rec = lf.properties.clone();
        if rec.placed.is_some() {
            return (rec, PlacedFrom::Record);
        }
        match self.server.download(&lf.version).ok().and_then(|b| p.read(&b).ok()) {
            Some(base) => {
                rec.placed = Some(synced_map(&base));
                (rec, PlacedFrom::Version)
            }
            None => (rec, PlacedFrom::Unknown),
        }
    }

    /// The server's fields and stored properties, as the copied keys.
    pub(super) fn server_side(&self, item: &str) -> std::result::Result<ServerSide, ServerError> {
        let fields = self.server.item_fields(item)?;
        let stored = self.server.properties(item)?;
        let mut values = BTreeMap::new();
        let mut skipped = Vec::new();
        for key in SYNCED {
            let text = if key == DESCRIPTION {
                Ok(fields.description.clone().unwrap_or_default())
            } else {
                match stored.get(key) {
                    Some(v) => props::server_text(v),
                    None => Ok(String::new()),
                }
            };
            match text.and_then(|t| props::fits_design(&t).map(|()| t)) {
                Ok(t) => {
                    values.insert(key.to_string(), t);
                }
                Err(why) => skipped.push((key.to_string(), why)),
            }
        }
        Ok(ServerSide { values, skipped, part_number: fields.part_number })
    }

    /// Whether the local file holds an edit of the user's: its hash is neither the record's
    /// version nor the hash the agent's own pull left.
    pub(super) fn user_edit(lf: &LocalFile, local_sha: &str) -> bool {
        local_sha != lf.sha256 && lf.properties.pulled_sha.as_deref() != Some(local_sha)
    }

    /// The record of a local copy after a flow put `bytes` in place: the agent's pull is no
    /// longer known, and the waiting pulls are cleared.
    pub(super) fn recorded_properties(&self, path: &ProjectPath, bytes: Option<&[u8]>) -> PropertyRecord {
        let mut rec = self.state.get(path).map(|f| f.properties.clone()).unwrap_or_default();
        rec.pulled_sha = None;
        rec.pull.clear();
        if let Some(p) = self.props_for(path) {
            rec.placed = bytes.and_then(|b| p.read(b).ok()).map(|d| synced_map(&d));
        }
        rec
    }

    /// Note that the agent put a version's bytes back into the local file.
    pub(super) fn placed_again(&mut self, path: &ProjectPath) {
        let Some(mut lf) = self.state.get(path).cloned() else { return };
        lf.properties.pulled_sha = None;
        if let Some(p) = self.props_for(path) {
            let bytes = std::fs::read(self.local_path(path)).ok();
            lf.properties.placed = bytes.and_then(|b| p.read(&b).ok()).map(|d| synced_map(&d));
        }
        self.state.put(lf);
    }

    /// Write `pulls` into the local design, and check that each key reads back its text.
    pub(super) fn write_pulls(
        &self,
        p: &Arc<dyn DesignProperties>,
        path: &ProjectPath,
        pulls: &BTreeMap<String, String>,
    ) -> std::result::Result<DesignValues, String> {
        let local = self.local_path(path);
        p.write(&local, pulls, None)?;
        let bytes = std::fs::read(&local).map_err(|e| e.to_string())?;
        let after = p.read(&bytes)?;
        for (key, text) in pulls {
            if after.get(key) != text.as_str() {
                return Err(format!("{key} didn't read back after the write"));
            }
        }
        Ok(after)
    }

    /// The design property step of a check-out. Never fails: what goes wrong goes into the note.
    /// `held_before` is true when the file was checked out here before this check-out.
    pub(super) fn after_check_out(&mut self, path: &ProjectPath, held_before: bool) -> PropertyNote {
        let mut note = PropertyNote::default();
        let Some(p) = self.props_for(path) else { return note };
        if self.state.get(path).is_none() {
            return note;
        }
        // Waiting design text goes first; the record is read again after it.
        note.absorb(self.send_waiting_for(path));
        let Some(lf) = self.state.get(path).cloned() else { return note };
        let bytes = match std::fs::read(self.local_path(path)) {
            Ok(b) => b,
            Err(e) => {
                note.notes.push(format!("The design properties were not checked: {e}."));
                return note;
            }
        };
        let design = match p.read(&bytes) {
            Ok(d) => d,
            Err(e) => {
                note.notes.push(format!("The design properties don't read: {e}."));
                return note;
            }
        };
        let server = match self.server_side(&lf.item) {
            Ok(s) => s,
            Err(e) => {
                note.notes.push(format!("The server's properties were not read: {e}."));
                return note;
            }
        };
        note.skipped = server.skipped;
        let (mut rec, from) = self.record_for_steps(&lf, &p);
        // A check-out that starts a new hold takes the server's text as the base, so the normal
        // rules apply. The record keeps the placed text that it read.
        let from = if held_before { from } else { PlacedFrom::Record };
        let mut pulls: BTreeMap<String, String> = BTreeMap::new();
        for key in SYNCED {
            let Some(s) = server.values.get(key) else { continue };
            if rec.push.contains_key(key) {
                continue;
            }
            match checked_step(&rec, from, key, design.get(key), s, lf.number) {
                Step::Agree => {
                    rec.agreed.insert(key.to_string(), Agreed { value: design.get(key).to_string(), version: lf.number });
                    rec.pull.remove(key);
                }
                Step::Pull => {
                    pulls.insert(key.to_string(), s.clone());
                }
                Step::Push => {}
                Step::Conflict => {
                    // A conflict is not a value that waits to be written: the check-in asks.
                    rec.pull.remove(key);
                    note.conflicts.push(key.to_string());
                }
            }
        }
        if !pulls.is_empty() {
            let sha = sha256_bytes(&bytes);
            let was_version = sha == lf.sha256 || lf.properties.pulled_sha.as_deref() == Some(sha.as_str());
            let keys: Vec<String> = pulls.keys().cloned().collect();
            match self.ensure_not_open(path) {
                Err(e) => {
                    note.notes.push(format!("{e}. The server's values wait, and the agent writes them at check-in."));
                    note.pull_waits = keys;
                    rec.pull.extend(pulls);
                }
                Ok(()) => match self.write_pulls(&p, path, &pulls) {
                    Ok(after) => {
                        for (key, s) in &pulls {
                            rec.agreed.insert(key.clone(), Agreed { value: s.clone(), version: lf.number });
                            rec.pull.remove(key);
                        }
                        rec.placed = Some(synced_map(&after));
                        rec.pulled_sha = if was_version {
                            std::fs::read(self.local_path(path)).ok().map(|b| sha256_bytes(&b))
                        } else {
                            None
                        };
                        note.pulled = keys;
                    }
                    Err(e) => {
                        note.notes.push(format!("The server's values could not be written into the design: {e}. They wait for the check-in."));
                        note.pull_waits = keys;
                        rec.pull.extend(pulls);
                    }
                },
            }
        }
        if from != PlacedFrom::Record {
            // The record keeps no placed text, so the next step reads it from the version again.
            // The agreed texts that this step added stay.
            rec.placed = lf.properties.placed.clone();
        }
        self.state.put(LocalFile { properties: rec, ..lf });
        note
    }

    /// The design property step of a get latest: it writes no file. Server changes wait in `pull`.
    pub(super) fn after_get_latest(&mut self, path: &ProjectPath) {
        if self.props_for(path).is_none() {
            return;
        }
        let Some(lf) = self.state.get(path).cloned() else { return };
        let Some(placed) = lf.properties.placed.clone() else { return };
        let Ok(server) = self.server_side(&lf.item) else { return };
        let mut rec = lf.properties.clone();
        for key in SYNCED {
            let Some(s) = server.values.get(key) else { continue };
            if rec.push.contains_key(key) {
                continue;
            }
            match step_for(&rec, key, text_of(&placed, key), s, lf.number) {
                Step::Agree => {
                    rec.agreed.insert(key.to_string(), Agreed { value: s.clone(), version: lf.number });
                    rec.pull.remove(key);
                }
                Step::Pull => {
                    rec.pull.insert(key.to_string(), s.clone());
                }
                // A conflict is not a value that waits to be written: the check-in asks.
                Step::Conflict => {
                    rec.pull.remove(key);
                }
                Step::Push => {}
            }
        }
        self.state.put(LocalFile { properties: rec, ..lf });
    }

    /// Send one key's text to the item: the description, or a property.
    pub(super) fn send_property(&self, item: &str, key: &str, text: &str) -> std::result::Result<(), ServerError> {
        if key == DESCRIPTION {
            return self.server.set_description(item, text);
        }
        self.server.set_property(item, key, &serde_json::Value::String(text.to_string()))
    }

    /// Send the waiting design text of `path` whose server text is still the one it waited over.
    /// A key whose server text changed since then is a conflict, and the check-in asks. The record
    /// is put back, not saved.
    pub(super) fn send_waiting_for(&mut self, path: &ProjectPath) -> PropertyNote {
        let mut note = PropertyNote::default();
        if self.props_for(path).is_none() {
            return note;
        }
        let Some(lf) = self.state.get(path).cloned() else { return note };
        if lf.properties.push.is_empty() {
            return note;
        }
        let server = match self.server_side(&lf.item) {
            Ok(s) => s,
            Err(e) => {
                note.notes.push(format!("The waiting design values were not sent: {e}."));
                return note;
            }
        };
        let mut rec = lf.properties.clone();
        let mut failed_once = false;
        for (key, w) in &lf.properties.push {
            let Some(s) = server.values.get(key.as_str()) else { continue };
            if s == &w.value {
                rec.agreed.insert(key.clone(), Agreed { value: w.value.clone(), version: w.version });
                rec.push.remove(key);
            } else if s == &w.over {
                match self.send_property(&lf.item, key, &w.value) {
                    Ok(()) => {
                        rec.agreed.insert(key.clone(), Agreed { value: w.value.clone(), version: w.version });
                        rec.push.remove(key);
                        note.pushed.push(key.clone());
                    }
                    Err(e) => {
                        note.push_waits.push(key.clone());
                        if !failed_once {
                            note.notes.push(format!("The server did not take the design's values: {e}. The agent sends them again."));
                            failed_once = true;
                        }
                    }
                }
            } else {
                note.conflicts.push(key.clone());
            }
        }
        self.state.put(LocalFile { properties: rec, ..lf });
        note
    }

    /// Send the design values that wait for the server (the always-running agent calls this on each tick).
    pub fn send_waiting_properties(&mut self) -> Result<Vec<(ProjectPath, PropertyNote)>> {
        let paths: Vec<ProjectPath> =
            self.state.files.values().filter(|lf| !lf.properties.push.is_empty()).map(|lf| lf.path.clone()).collect();
        let mut out = Vec::new();
        for path in &paths {
            let note = self.send_waiting_for(path);
            if !note.is_empty() {
                out.push((path.clone(), note));
            }
        }
        if !paths.is_empty() {
            self.save_state()?;
        }
        Ok(out)
    }

    /// The design property step of one check-in, made before the upload. `choose` settles the keys
    /// that changed on both sides. A generated part never asks and never writes into its bytes.
    pub(super) fn plan_check_in(
        &mut self,
        path: &ProjectPath,
        bytes: &[u8],
        generated: bool,
        choose: &mut Chooser<'_>,
    ) -> Result<CheckInPlan> {
        let mut plan = CheckInPlan::default();
        let Some(p) = self.props_for(path) else { return Ok(plan) };
        plan.note.absorb(self.send_waiting_for(path));
        let Some(lf) = self.state.get(path).cloned() else { return Ok(plan) };
        let design = match p.read(bytes) {
            Ok(d) => d,
            Err(e) => {
                plan.note.notes.push(format!("The design properties don't read: {e}. They were not copied."));
                return Ok(plan);
            }
        };
        let server = match self.server_side(&lf.item) {
            Ok(s) => s,
            Err(e) => {
                plan.note.notes.push(format!("The server's properties were not read: {e}. The agent copies them at the next check-in."));
                return Ok(plan);
            }
        };
        plan.on = true;
        plan.note.skipped = server.skipped.clone();
        plan.design_part_number = Some(design.get(PART_NUMBER).to_string());
        plan.item_part_number = server.part_number.clone();
        let (rec, from) = self.record_for_steps(&lf, &p);
        let mut pulls: BTreeMap<String, String> = BTreeMap::new();
        let mut conflicts: Vec<Conflict> = Vec::new();
        for key in SYNCED {
            let Some(s) = server.values.get(key) else { continue };
            let d = design.get(key);
            match checked_step(&rec, from, key, d, s, lf.number) {
                Step::Agree => {
                    plan.agrees.insert(key.to_string(), d.to_string());
                }
                Step::Push => {
                    plan.pushes.insert(key.to_string(), (d.to_string(), s.clone()));
                }
                Step::Pull => {
                    pulls.insert(key.to_string(), s.clone());
                }
                Step::Conflict => conflicts.push(Conflict { key: key.to_string(), design: d.to_string(), server: s.clone() }),
            }
        }
        if generated {
            // The server keeps its text: the agent writes nothing into a generated part.
            if !conflicts.is_empty() {
                let keys: Vec<String> = conflicts.iter().map(|c| c.key.clone()).collect();
                plan.note.notes.push(format!("The server's values were kept for: {}.", keys.join(", ")));
                plan.note.conflicts = keys;
            }
            return Ok(plan);
        }
        // Server text that the user keeps: its design text, for the waiting case below.
        let mut chose_server: BTreeMap<String, String> = BTreeMap::new();
        if !conflicts.is_empty() {
            let choice = choose(path, &conflicts);
            let Some(choice) = choice.filter(|m| conflicts.iter().all(|c| m.contains_key(&c.key))) else {
                return Err(WorkspaceError::PropertyConflict { path: path.clone(), conflicts });
            };
            for c in conflicts {
                match choice[&c.key] {
                    Side::Design => {
                        plan.pushes.insert(c.key, (c.design, c.server));
                    }
                    Side::Server => {
                        pulls.insert(c.key.clone(), c.server.clone());
                        chose_server.insert(c.key, c.design);
                    }
                }
            }
        }
        if !pulls.is_empty() {
            let keys: Vec<String> = pulls.keys().cloned().collect();
            let waits = match self.ensure_not_open(path) {
                Err(e) => {
                    plan.note.notes.push(format!("{e}. The server's values wait, and the agent writes them at the next check-out or check-in."));
                    true
                }
                Ok(()) => match self.write_pulls(&p, path, &pulls) {
                    Ok(_) => {
                        let written = read_file(&self.local_path(path))?;
                        // A file that held no edit of the user's still holds none: if the upload
                        // fails, an undo puts the version back.
                        let before = sha256_bytes(bytes);
                        if before == lf.sha256 || lf.properties.pulled_sha.as_deref() == Some(before.as_str()) {
                            let mut kept = lf.clone();
                            kept.properties.pulled_sha = Some(sha256_bytes(&written));
                            self.state.put(kept);
                            self.save_state()?;
                        }
                        plan.bytes = Some(written);
                        for (key, s) in &pulls {
                            plan.agrees.insert(key.clone(), s.clone());
                        }
                        plan.note.pulled = keys.clone();
                        false
                    }
                    Err(e) => {
                        plan.note.notes.push(format!("The server's values could not be written into the design: {e}. They wait."));
                        true
                    }
                },
            };
            if waits {
                plan.note.pull_waits = keys;
                for key in pulls.keys() {
                    if let Some(design_text) = chose_server.get(key) {
                        plan.kept_server.insert(key.clone(), design_text.clone());
                    }
                }
                plan.pull_waits = pulls;
            }
        }
        Ok(plan)
    }

    /// The record after a check-in's upload: what agreed, what was sent, and what waits. Returns
    /// what the user should know. The record is put back, not saved.
    pub(super) fn finish_check_in(&mut self, path: &ProjectPath, plan: CheckInPlan, version: u32) -> PropertyNote {
        let mut note = plan.note;
        if !plan.on {
            return note;
        }
        let Some(lf) = self.state.get(path).cloned() else { return note };
        let mut rec = lf.properties.clone();
        for (key, value) in &plan.agrees {
            rec.agreed.insert(key.clone(), Agreed { value: value.clone(), version });
            rec.push.remove(key);
            rec.pull.remove(key);
        }
        let mut failed_once = false;
        for (key, (design, over)) in &plan.pushes {
            match self.send_property(&lf.item, key, design) {
                Ok(()) => {
                    rec.agreed.insert(key.clone(), Agreed { value: design.clone(), version });
                    rec.push.remove(key);
                    rec.pull.remove(key);
                    note.pushed.push(key.clone());
                }
                Err(e) => {
                    rec.push.insert(key.clone(), WaitingPush { value: design.clone(), over: over.clone(), version });
                    rec.pull.remove(key);
                    note.push_waits.push(key.clone());
                    if !failed_once {
                        note.notes.push(format!("The server did not take the design's values: {e}. The agent sends them again."));
                        failed_once = true;
                    }
                }
            }
        }
        for (key, server_text) in &plan.pull_waits {
            rec.pull.insert(key.clone(), server_text.clone());
        }
        // The user kept the server's text, so the design's text counts as old: the next check-out
        // writes the server's. A push of the design's older text that waits goes too.
        for (key, design_text) in &plan.kept_server {
            rec.agreed.insert(key.clone(), Agreed { value: design_text.clone(), version });
            rec.push.remove(key);
        }
        match (plan.design_part_number.as_deref(), plan.item_part_number.as_deref()) {
            (Some(d), Some(i)) if !i.is_empty() && d != i => {
                if d.is_empty() {
                    note.notes.push(format!(
                        "The design has no part number, and the item's is \"{i}\". The agent writes it into the design at the next check-out, when the design is not open and its part number does not follow an expression."
                    ));
                } else {
                    note.notes.push(format!(
                        "The design's part number is \"{d}\", and the item's is \"{i}\". The agent writes a part number only into a design that has none."
                    ));
                }
            }
            _ => {}
        }
        self.state.put(LocalFile { properties: rec, ..lf });
        note
    }

    /// [`Workspace::add`] for a design that has properties: its part number and description go into
    /// the create call, and the stamp goes into the design before the create. The server's part
    /// number is written into the design after the create, in its own write. If that write fails,
    /// the add goes on without it. The properties go to the server after the add.
    pub(super) fn add_copying(
        &mut self,
        path: &ProjectPath,
        p: Arc<dyn DesignProperties>,
        uses: &Uses,
        mode: AddMode,
    ) -> Result<(Item, PropertyNote)> {
        self.ensure_not_open(path)?;
        let local = self.local_path(path);
        let bytes = read_file(&local)?;
        // The property write after this read changes no feature, so the bodies are those of these bytes.
        let uses = &Uses { own_bodies: self.own_bodies_of(path, &bytes), ..uses.clone() };
        let design = p
            .read(&bytes)
            .map_err(|why| WorkspaceError::Io(format!("{path}: the design properties don't read ({why}), so it was not added")))?;
        let writes = mode.design_writes;
        let stamp: Option<(String, Arc<dyn DesignStamp>, String)> =
            self.stamper(path).filter(|_| writes).map(|(key, s)| (key, s, crate::stamp::new_design_id()));
        let mut note = PropertyNote::default();
        let mut fields = ItemFields::default();
        let description = design.get(DESCRIPTION);
        if !description.is_empty() {
            fields.description = Some(description.to_string());
        }
        let expression = design.part_number_expression;
        let own = design.get(PART_NUMBER).to_string();
        // Whether the server's number goes into the design with the stamp.
        let mut write_number = false;
        // With writes off, a taken own number is left out of the create call, and the note names
        // the number the server gave after the add.
        let mut taken_own: Option<String> = None;
        if own.is_empty() {
            write_number = writes && !expression;
        } else {
            match self.server.part_number_taken(&own) {
                Ok(true) if !writes => taken_own = Some(own),
                Ok(true) if expression => return Err(WorkspaceError::PartNumberTaken { path: path.clone(), number: own }),
                Ok(true) => {
                    write_number = true;
                    note.notes.push(format!("Part number {own} is another item's, so the server numbered this item."));
                }
                _ => fields.part_number = Some(own),
            }
        }
        // The stamp goes into the design before anything is created, so a failed write adds nothing.
        if let Some((key, s, id)) = stamp.as_ref() {
            self.stamp_local(path, key, s, id)?;
        }
        let mut failed: Option<String> = None;
        let mut sent = String::new();
        let result = self.add_once(path, &p, uses, &fields, write_number, &mut failed, &mut sent);
        let item = match result {
            Ok(item) => item,
            Err(e) => {
                // The part number was taken after the check: retry once with the server's number,
                // unless it follows an expression.
                let Some(number) = fields.part_number.clone() else { return Err(e.into()) };
                if matches!(e, ServerError::Exists(_)) || !matches!(self.server.part_number_taken(&number), Ok(true)) {
                    return Err(e.into());
                }
                if expression && writes {
                    return Err(WorkspaceError::PartNumberTaken { path: path.clone(), number });
                }
                if writes {
                    note.notes.push(format!("Part number {number} is another item's, so the server numbered this item."));
                } else {
                    taken_own = Some(number);
                }
                fields.part_number = None;
                // The retry writes its own number, so a failure of the first try no longer counts.
                failed = None;
                self.add_once(path, &p, uses, &fields, writes, &mut failed, &mut sent)?
            }
        };
        self.record(path, &item.current, false);
        let mark = set_read_only(&local, true);
        if let Some(own) = taken_own {
            let server_number = self.server.item_fields(&item.id).ok().and_then(|f| f.part_number).filter(|n| !n.is_empty()).unwrap_or_else(|| sent.clone());
            note.notes.push(format!("Part number {own} is another item's, so the server numbered this item {server_number}."));
        }
        let number = read_file(&local).ok().and_then(|after| p.read(&after).ok()).map(|d| d.get(PART_NUMBER).to_string()).unwrap_or_default();
        if write_number {
            match failed {
                Some(why) => {
                    let server_number = self.server.item_fields(&item.id).ok().and_then(|f| f.part_number).filter(|n| !n.is_empty()).unwrap_or(sent);
                    note.notes.push(format!(
                        "The server numbered the item {server_number}. The agent could not write it into the design: {why}. Version 1 has no part number."
                    ));
                }
                None if !number.is_empty() => {
                    note.notes.push(format!("The server numbered the item {number}, and the agent wrote it into the design."));
                }
                None => {}
            }
        }
        note.absorb(self.after_add(path, item.current.number, false));
        self.save_state()?;
        if let Err(e) = mark {
            return Err(WorkspaceError::Io(format!("{path} is in the PDM as version {}, but {e}", item.current.number)));
        }
        Ok((item, note))
    }

    /// One try of the add of a design: the server numbers it, and `first` writes version 1 with
    /// `write_number`. The number the server gave is kept in `sent`, and a failed write in `failed`.
    #[allow(clippy::too_many_arguments)]
    fn add_once(
        &self,
        path: &ProjectPath,
        p: &Arc<dyn DesignProperties>,
        uses: &Uses,
        fields: &ItemFields,
        write_number: bool,
        failed: &mut Option<String>,
        sent: &mut String,
    ) -> std::result::Result<Item, ServerError> {
        let mut first = |number: &str| {
            *sent = number.to_string();
            self.first_version(path, p, write_number, number, &mut *failed)
        };
        self.server.add_numbered(path, &self.holder, uses, fields, &mut first)
    }

    /// The bytes of version 1 of a design that is being added. With `write_number`, the server's
    /// part number is written into the design and read back. A failed write is not an error here:
    /// its reason is set in `failed`, and the design goes up as it was.
    fn first_version(
        &self,
        path: &ProjectPath,
        p: &Arc<dyn DesignProperties>,
        write_number: bool,
        number: &str,
        failed: &mut Option<String>,
    ) -> std::result::Result<Vec<u8>, String> {
        let local = self.local_path(path);
        if write_number && !number.is_empty() {
            let values = BTreeMap::from([(PART_NUMBER.to_string(), number.to_string())]);
            let written = p.write(&local, &values, None).and_then(|()| {
                let bytes = std::fs::read(&local).map_err(|e| e.to_string())?;
                if p.read(&bytes)?.get(PART_NUMBER) == number {
                    Ok(())
                } else {
                    Err("the part number didn't read back after the write".to_string())
                }
            });
            if let Err(why) = written {
                *failed = Some(why);
            }
        }
        std::fs::read(&local).map_err(|e| e.to_string())
    }

    /// The design property step after a design was added as version `version`. A design is the
    /// source: its values go to the server, and an empty server value takes the design's text
    /// unless the item is generated. Returns what the user should know. The record is put back.
    pub(super) fn after_add(&mut self, path: &ProjectPath, version: u32, generated: bool) -> PropertyNote {
        let mut note = PropertyNote::default();
        let Some(lf) = self.state.get(path).cloned() else { return note };
        let Some(placed) = lf.properties.placed.clone() else { return note };
        let mut rec = lf.properties.clone();
        let server = match self.server_side(&lf.item) {
            Ok(s) => s,
            Err(e) => {
                for (key, value) in &placed {
                    rec.push.insert(key.clone(), WaitingPush { value: value.clone(), over: String::new(), version });
                    note.push_waits.push(key.clone());
                }
                note.notes.push(format!("The server's properties were not read: {e}. The agent sends the design's values later."));
                self.state.put(LocalFile { properties: rec, ..lf });
                return note;
            }
        };
        let mut failed_once = false;
        for key in SYNCED {
            let Some(s) = server.values.get(key) else { continue };
            let d = text_of(&placed, key).to_string();
            if &d == s {
                rec.agreed.insert(key.to_string(), Agreed { value: d, version });
            } else if d.is_empty() {
                if !generated {
                    rec.pull.insert(key.to_string(), s.clone());
                }
            } else {
                match self.send_property(&lf.item, key, &d) {
                    Ok(()) => {
                        rec.agreed.insert(key.to_string(), Agreed { value: d, version });
                        note.pushed.push(key.to_string());
                    }
                    Err(e) => {
                        rec.push.insert(key.to_string(), WaitingPush { value: d, over: s.clone(), version });
                        note.push_waits.push(key.to_string());
                        if !failed_once {
                            note.notes.push(format!("The server did not take the design's values: {e}. The agent sends them again."));
                            failed_once = true;
                        }
                    }
                }
            }
        }
        self.state.put(LocalFile { properties: rec, ..lf });
        note
    }

    /// The design and the server side by side, for each copied key.
    pub fn properties_view(&self, path: &ProjectPath) -> Result<PropertiesView> {
        let lf = self.state.get(path).cloned().ok_or_else(|| WorkspaceError::NotInPdm(path.clone()))?;
        let Some(p) = self.props_for(path) else {
            return Ok(PropertiesView {
                path: path.clone(),
                on: false,
                keys: Vec::new(),
                design_part_number: None,
                item_part_number: None,
                part_number_expression: false,
                notes: Vec::new(),
            });
        };
        let mut notes = Vec::new();
        let design = match std::fs::read(self.local_path(path)).map_err(|e| e.to_string()).and_then(|b| p.read(&b)) {
            Ok(d) => Some(d),
            Err(e) => {
                notes.push(format!("The design doesn't read: {e}."));
                None
            }
        };
        let server = match self.server_side(&lf.item) {
            Ok(s) => Some(s),
            Err(e) => {
                notes.push(format!("The server was not read: {e}."));
                None
            }
        };
        let (rec, from) = self.record_for_steps(&lf, &p);
        let keys = SYNCED
            .iter()
            .map(|key| {
                let design_text = design.as_ref().map(|d| d.get(key).to_string());
                let server_text = server.as_ref().and_then(|s| s.values.get(*key).cloned());
                let step = match (&design_text, &server_text) {
                    (Some(d), Some(s)) => Some(checked_step(&rec, from, key, d, s, lf.number)),
                    _ => None,
                };
                KeyView {
                    key: (*key).to_string(),
                    design: design_text,
                    server: server_text,
                    agreed: lf.properties.agreed.get(*key).map(|a| a.value.clone()),
                    step,
                    waiting_push: lf.properties.push.get(*key).map(|w| w.value.clone()),
                    waiting_pull: lf.properties.pull.get(*key).cloned(),
                    skipped: server.as_ref().and_then(|s| s.skipped.iter().find(|(k, _)| k.as_str() == *key).map(|(_, why)| why.clone())),
                }
            })
            .collect();
        let design_part_number = design.as_ref().map(|d| d.get(PART_NUMBER)).filter(|s| !s.is_empty()).map(str::to_string);
        Ok(PropertiesView {
            path: path.clone(),
            on: true,
            keys,
            design_part_number,
            item_part_number: server.as_ref().and_then(|s| s.part_number.clone()),
            part_number_expression: design.as_ref().is_some_and(|d| d.part_number_expression),
            notes,
        })
    }
}
