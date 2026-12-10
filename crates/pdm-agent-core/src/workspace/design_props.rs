//! The design property step of the workspace flows ([`crate::props`]): which side changed, the
//! writes into the design, and what the user sees.

use super::{Result, Workspace, WorkspaceError};
use crate::hash::sha256_bytes;
use crate::paths::ProjectPath;
use crate::props::{self, Agreed, DESCRIPTION, DesignProperties, DesignValues, PART_NUMBER, SYNCED, Step};
use crate::server::ServerError;
use crate::store::{LocalFile, PropertyRecord};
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
    pub(super) fn after_check_out(&mut self, path: &ProjectPath) -> PropertyNote {
        let mut note = PropertyNote::default();
        let Some(p) = self.props_for(path) else { return note };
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
        let mut rec = lf.properties.clone();
        let mut pulls: BTreeMap<String, String> = BTreeMap::new();
        for key in SYNCED {
            let Some(s) = server.values.get(key) else { continue };
            if rec.push.contains_key(key) {
                continue;
            }
            match step_for(&rec, key, design.get(key), s, lf.number) {
                Step::Agree => {
                    rec.agreed.insert(key.to_string(), Agreed { value: design.get(key).to_string(), version: lf.number });
                    rec.pull.remove(key);
                }
                Step::Pull => {
                    pulls.insert(key.to_string(), s.clone());
                }
                Step::Push => {}
                Step::Conflict => note.conflicts.push(key.to_string()),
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
                Step::Pull | Step::Conflict => {
                    rec.pull.insert(key.to_string(), s.clone());
                }
                Step::Push => {}
            }
        }
        self.state.put(LocalFile { properties: rec, ..lf });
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
        let keys = SYNCED
            .iter()
            .map(|key| {
                let design_text = design.as_ref().map(|d| d.get(key).to_string());
                let server_text = server.as_ref().and_then(|s| s.values.get(*key).cloned());
                let step = match (&design_text, &server_text) {
                    (Some(d), Some(s)) => Some(step_for(&lf.properties, key, d, s, lf.number)),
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
