//! The files a design links, sent as the references of each new version at add and check-in.

use super::{AddMode, Result, Workspace, WorkspaceError};
use crate::fsutil::read_file;
use crate::links::{DesignLinks, LinkTarget, link_target, real_target};
use crate::paths::ProjectPath;
use crate::server::{BomType, Link, LinkKind, MAX_REFERENCES, Unresolved, Uses, collapse_links, collapse_unresolved, unresolved_name_fault};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The most characters of a name that a note shows. A longer name is cut and ends with "...".
const NOTE_NAME_CHARS: usize = 80;

/// What the reference step did for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReferenceNote {
    /// How many versions in the PDM the new version uses.
    pub sent: usize,
    /// Files the agent added to the PDM first, because the file links them (all levels).
    pub added: Vec<ProjectPath>,
    /// Links that are not in the PDM: the path as the file holds it, and why.
    pub unresolved: Vec<(String, String)>,
    /// Other things the user should know.
    pub notes: Vec<String>,
}

impl ReferenceNote {
    pub fn is_empty(&self) -> bool {
        self.sent == 0 && self.added.is_empty() && self.unresolved.is_empty() && self.notes.is_empty()
    }

    /// One plain sentence for each thing that happened.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        match self.sent {
            0 => {}
            1 => out.push("The new version uses 1 file in the PDM.".into()),
            n => out.push(format!("The new version uses {n} files in the PDM.")),
        }
        if !self.added.is_empty() {
            let list: Vec<String> = self.added.iter().map(ToString::to_string).collect();
            let them = if list.len() == 1 { "it" } else { "them" };
            out.push(format!("The agent added {} to the PDM first, because the design links {them}.", list.join(", ")));
        }
        for (name, why) in &self.unresolved {
            out.push(format!("{} is not in the PDM ({why}).", shown_name(name)));
        }
        out.extend(self.notes.iter().cloned());
        out
    }
}

/// A file to add with a link plan: the kind and BOM type of each use, and the link text.
pub(super) type PlannedAdd = (ProjectPath, Vec<(LinkKind, BomType)>, String);

/// The links of one file, sorted before anything changes. `Workspace::link_plan` gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkPlan {
    /// Links to versions that the agent knows (rules 1 and 3).
    pub(super) links: Vec<Link>,
    /// Files to add first (rule 4), once each, with the kind and BOM type of each use the file has, and the link text.
    pub(super) to_add: Vec<PlannedAdd>,
    /// Links that are not in the PDM, and why (rules 3 to 7).
    pub(super) unresolved: Vec<(Unresolved, String)>,
    /// Linked files with an edit of the user's (rule 2), or with other bytes than the server's (rule 3).
    pub changed: Vec<ProjectPath>,
    /// Files to add that are open in a program (rule 4).
    pub open: Vec<ProjectPath>,
    /// Files that the files to add link, at every level below, that are added with them.
    pub(super) deeper: Vec<ProjectPath>,
    /// Other things the user should know.
    pub(super) notes: Vec<String>,
    /// The links of the file were read (a reader exists for its kind, and it read them).
    pub(super) read: bool,
}

impl LinkPlan {
    /// The files to add first, at every level, each once: the linked files, then theirs.
    pub fn files_to_add(&self) -> Vec<ProjectPath> {
        let mut out = Vec::new();
        for path in self.to_add.iter().map(|(path, _, _)| path).chain(&self.deeper) {
            push_path(&mut out, path.clone());
        }
        out
    }
}

/// Adds `path` to `list` unless it is there already.
fn push_path(list: &mut Vec<ProjectPath>, path: ProjectPath) {
    if !list.iter().any(|p| p.key() == path.key()) {
        list.push(path);
    }
}

/// Adds `line` to `notes` unless it is there already, so that each note is said once.
fn push_note(notes: &mut Vec<String>, line: String) {
    if !notes.contains(&line) {
        notes.push(line);
    }
}

/// Adds `item` to `list` `n` times: one entry for each use of a link.
fn push_times<T: Clone>(list: &mut Vec<T>, item: T, n: usize) {
    list.extend(std::iter::repeat_n(item, n));
}

/// The note for a design with BOM types on a server that does not keep them. It is about the server,
/// so a linked file's note is not said again with its name.
const TYPES_NOT_KEPT: &str = "The server does not keep BOM types, so every use counts as normal.";

/// The reason for a link that is not in the PDM and is not added.
const MISSING_HERE: &str = "missing here";

/// The form of a name in a note. An empty name is shown as a phrase. A name over 80 characters
/// is cut and ends with "...". Control characters show as "?", so the note stays on one line.
fn shown_name(name: &str) -> String {
    if name.is_empty() {
        return "(a link with an empty name)".into();
    }
    let cut: String = name.chars().take(NOTE_NAME_CHARS).collect();
    let shown = if name.chars().count() > NOTE_NAME_CHARS { format!("{cut}...") } else { cut };
    shown.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// The note for an unresolved name that the server does not take.
fn fault_note(name: &str, reason: &str) -> String {
    if name.is_empty() {
        return "A link with an empty name is not sent to the server.".into();
    }
    format!("{}: {reason}, so the server does not get it.", shown_name(name))
}

impl Workspace<'_> {
    /// Whether the design in `bytes`, the file at `path`, has bodies of its own (see [`crate::links::DesignLinks::own_bodies`]).
    pub(super) fn own_bodies_of(&self, path: &ProjectPath, bytes: &[u8]) -> Option<bool> {
        self.links_for(path).and_then(|reader| reader.own_bodies(bytes))
    }

    /// Read the links of design files with these readers (from `Registry::design_links`). An empty list turns the step off.
    pub fn set_design_links(&mut self, readers: Vec<Arc<dyn DesignLinks>>) {
        self.design_links = readers;
    }

    /// The reader for `path`'s type, when its links are read.
    pub(super) fn links_for(&self, path: &ProjectPath) -> Option<Arc<dyn DesignLinks>> {
        let ext = path.file_name().rsplit_once('.')?.1.to_ascii_lowercase();
        self.design_links.iter().find(|r| r.extensions().contains(&ext)).map(Arc::clone)
    }

    /// The links of the local file at `path`, sorted as an add or check-in would send them. It
    /// changes nothing.
    pub fn link_plan(&self, path: &ProjectPath) -> Result<LinkPlan> {
        let bytes = read_file(&self.local_path(path))?;
        let mut plan = self.plan_links(path, &bytes, &BTreeSet::new())?;
        self.plan_deeper(path, &mut plan, &BTreeSet::new())?;
        Ok(plan)
    }

    /// The plan of an add or check-in: [`Workspace::plan_links`], with the files to add checked at
    /// every level, refused when a file at any level is not ready. It changes nothing.
    pub(super) fn plan_ready(&self, path: &ProjectPath, bytes: &[u8], adding: &BTreeSet<String>) -> Result<LinkPlan> {
        let mut plan = self.plan_links(path, bytes, adding)?;
        self.plan_deeper(path, &mut plan, adding)?;
        Self::refuse_unready(path, &plan)?;
        Ok(plan)
    }

    /// Read the files to add, and the files they link, at every level below, before anything is
    /// added. A file there that is changed or open goes into `plan.changed` or `plan.open`, and a
    /// file there to add goes into `plan.deeper`.
    fn plan_deeper(&self, path: &ProjectPath, plan: &mut LinkPlan, adding: &BTreeSet<String>) -> Result<()> {
        let mut seen = adding.clone();
        seen.insert(path.key());
        let mut queue = plan.files_to_add();
        while let Some(child) = queue.pop() {
            if !seen.insert(child.key()) {
                continue;
            }
            let Ok(bytes) = std::fs::read(self.local_path(&child)) else { continue };
            let below = self.plan_links(&child, &bytes, &seen)?;
            let more = below.files_to_add();
            for p in below.changed {
                push_path(&mut plan.changed, p);
            }
            for p in below.open {
                push_path(&mut plan.open, p);
            }
            for p in more {
                if !plan.to_add.iter().any(|(q, _, _)| q.key() == p.key()) {
                    push_path(&mut plan.deeper, p.clone());
                }
                queue.push(p);
            }
        }
        Ok(())
    }

    /// The links of `bytes`, the file at `path`, sorted (rules 1 to 7 and 12). `adding` holds the
    /// files that this add is adding further up. It changes nothing.
    pub(super) fn plan_links(&self, path: &ProjectPath, bytes: &[u8], adding: &BTreeSet<String>) -> Result<LinkPlan> {
        let mut plan = LinkPlan::default();
        if !self.server.keeps_links() {
            return Ok(plan);
        }
        let Some(reader) = self.links_for(path) else { return Ok(plan) };
        let found = match reader.read(bytes) {
            Ok(found) => found,
            Err(why) => {
                plan.notes.push(format!("The links of {path} don't read ({why}). The new version has no references."));
                return Ok(plan);
            }
        };
        plan.read = true;
        // Each unknown type word of the file is said once. Its uses count as normal.
        let unknown: BTreeSet<&String> = found.iter().filter_map(|l| l.unknown_bom_type.as_ref()).collect();
        for word in unknown {
            push_note(&mut plan.notes, format!("{path}: the BOM type \"{}\" is new to this agent, so it counts as normal.", shown_name(word)));
        }
        // A typed use that the server does not keep is said once. Such a use counts as normal on the server.
        let typed = found.iter().any(|l| !l.from_drawing && l.bom_type != BomType::Normal);
        if typed && !self.server.keeps_bom_types() {
            push_note(&mut plan.notes, TYPES_NOT_KEPT.into());
        }
        for link in found {
            let kind = if link.from_drawing { LinkKind::Drawing } else { LinkKind::Model };
            // A drawing's source is always normal. Each use of the link is one entry, so a part placed twice counts twice.
            let bom_type = if link.from_drawing { BomType::Normal } else { link.bom_type };
            let n = link.count.max(1) as usize;
            let text = link.path;
            // A path under the root may be a symlink or junction to a file outside it. The real
            // file is checked before anything reads it.
            let target = match link_target(&self.root, path, &text) {
                LinkTarget::UnderRoot(child) => real_target(&self.root, child),
                outside => outside,
            };
            let child = match target {
                LinkTarget::Outside => {
                    push_times(&mut plan.unresolved, (Unresolved { name: text, kind, bom_type }, "outside the PDM folder".into()), n);
                    continue;
                }
                LinkTarget::UnderRoot(child) => child,
            };
            // Rule 6: the file itself is left out. Rule 7: a file that this add is adding is a cycle.
            if child.key() == path.key() {
                continue;
            }
            if adding.contains(&child.key()) {
                push_times(&mut plan.unresolved, (Unresolved { name: text, kind, bom_type }, "links back to a file that is being added".into()), n);
                continue;
            }
            if let Some(lf) = self.state.get(&child) {
                if self.has_local_edits(&child)? {
                    push_path(&mut plan.changed, child);
                } else {
                    push_times(&mut plan.links, Link { item: lf.item.clone(), version: lf.version.clone(), kind, bom_type }, n);
                }
                continue;
            }
            if let Some(item) = self.server.find(&child)? {
                match self.local_sha(&child)? {
                    Some(sha) if sha == item.current.sha256 => {
                        push_times(&mut plan.links, Link { item: item.id.clone(), version: item.current.id.clone(), kind, bom_type }, n);
                    }
                    Some(_) => push_path(&mut plan.changed, child),
                    None => push_times(&mut plan.unresolved, (Unresolved { name: text, kind, bom_type }, MISSING_HERE.into()), n),
                }
                continue;
            }
            if !self.local_path(&child).is_file() {
                push_times(&mut plan.unresolved, (Unresolved { name: text, kind, bom_type }, MISSING_HERE.into()), n);
                continue;
            }
            if self.ensure_not_open(&child).is_err() {
                push_path(&mut plan.open, child.clone());
            }
            // One file, one add, with one kind and BOM type for each use. The kinds are sorted at the collapse.
            match plan.to_add.iter_mut().find(|(p, _, _)| p.key() == child.key()) {
                Some((_, kinds, _)) => push_times(kinds, (kind, bom_type), n),
                None => {
                    let mut kinds = Vec::with_capacity(n);
                    push_times(&mut kinds, (kind, bom_type), n);
                    plan.to_add.push((child, kinds, text));
                }
            }
        }
        Ok(plan)
    }

    /// Refuse when the plan names a file that is not ready (rule 2 and rule 4's open files).
    pub(super) fn refuse_unready(path: &ProjectPath, plan: &LinkPlan) -> Result<()> {
        if plan.changed.is_empty() && plan.open.is_empty() {
            return Ok(());
        }
        Err(WorkspaceError::LinkedNotReady { path: path.clone(), changed: plan.changed.clone(), open: plan.open.clone() })
    }

    /// Add the plan's files first (rule 4), and build the uses of the new version. A file that a
    /// sibling already added is linked as it is. A failed add becomes an unresolved name.
    pub(super) fn add_linked(&mut self, plan: LinkPlan, adding: &mut BTreeSet<String>, note: &mut ReferenceNote, mode: AddMode) -> Uses {
        let read = plan.read;
        let mut links = plan.links;
        let mut unresolved = plan.unresolved;
        for line in plan.notes {
            push_note(&mut note.notes, line);
        }
        for (child, kinds, text) in plan.to_add {
            if let Some(lf) = self.state.get(&child) {
                for (kind, bom_type) in kinds {
                    links.push(Link { item: lf.item.clone(), version: lf.version.clone(), kind, bom_type });
                }
                continue;
            }
            match self.add_inner(&child, adding, mode) {
                Ok(added) => {
                    for (kind, bom_type) in kinds {
                        links.push(Link { item: added.item.id.clone(), version: added.item.current.id.clone(), kind, bom_type });
                    }
                    // What the linked file's own reference step found is said with its name.
                    for (name, why) in &added.references.unresolved {
                        note.notes.push(format!("{child} links {}, which is not in the PDM ({why}).", shown_name(name)));
                    }
                    // A line that already names the file is not named again, and so is the line about the server.
                    let named = format!("{child}: ");
                    for line in &added.references.notes {
                        let line = if line.starts_with(&named) || line == TYPES_NOT_KEPT { line.clone() } else { format!("{child}: {line}") };
                        push_note(&mut note.notes, line);
                    }
                    note.added.push(child);
                    note.added.extend(added.references.added);
                }
                Err(e) => {
                    if let WorkspaceError::AfterAdding { added, .. } = &e {
                        note.added.extend(added.iter().cloned());
                    }
                    for (kind, bom_type) in kinds {
                        unresolved.push((Unresolved { name: text.clone(), kind, bom_type }, format!("not added: {e}")));
                    }
                }
            }
        }
        // The raw uses go to the HTTP step, which counts them. A name the server does not take is
        // left out alone, and each distinct name is said once to the user.
        let mut names = Vec::new();
        let mut refused_names: BTreeSet<String> = BTreeSet::new();
        for (entry, why) in unresolved {
            if !note.unresolved.iter().any(|(name, old)| *name == entry.name && *old == why) {
                note.unresolved.push((entry.name.clone(), why));
            }
            let Some(reason) = unresolved_name_fault(&entry.name) else {
                names.push(entry);
                continue;
            };
            if refused_names.insert(entry.name.clone()) {
                note.notes.push(fault_note(&entry.name, reason));
            }
        }
        let uses = Uses {
            links,
            unresolved: if self.server.keeps_unresolved() { names } else { Vec::new() },
            reported: read,
            own_bodies: None,
        };
        // The limit counts distinct targets: a file used twice is one reference. Over the limit by
        // the links alone, the version has no references. Over it with the names, the links stay.
        let distinct_links = collapse_links(&uses.links).len();
        let distinct_names = collapse_unresolved(&uses.unresolved).len();
        if distinct_links > MAX_REFERENCES {
            note.notes.push(format!("The design links more than {MAX_REFERENCES} files, so the new version has no references."));
            return Uses::default();
        }
        if distinct_links + distinct_names > MAX_REFERENCES {
            note.notes.push(format!(
                "The design links more than {MAX_REFERENCES} files, so the new version keeps its {distinct_links} files in the PDM and leaves out the {distinct_names} names of files that are not in the PDM."
            ));
            return Uses { links: uses.links, unresolved: Vec::new(), reported: uses.reported, own_bodies: uses.own_bodies };
        }
        uses
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_name_gives_one_form_for_every_note() {
        assert_eq!(shown_name(""), "(a link with an empty name)");
        assert_eq!(shown_name("a\nb"), "a?b");
        let long = "x".repeat(100);
        assert_eq!(shown_name(&long), format!("{}...", "x".repeat(80)));
        let note = ReferenceNote { unresolved: vec![("a\nb".into(), "missing here".into())], ..Default::default() };
        assert_eq!(note.lines(), vec!["a?b is not in the PDM (missing here).".to_string()]);
    }
}
