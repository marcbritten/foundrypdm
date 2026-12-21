//! The plan of an import, for one file: what an add would do, decided before anything changes.
//!
//! [`Workspace::import_check`] reads only. It writes no file, no record and nothing on the server.

use super::{AddMode, Added, Result, Workspace, WorkspaceError};
use crate::fsutil::set_read_only;
use crate::paths::ProjectPath;
use crate::server::ServerError;

/// What the import did with one file.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Imported {
    /// The file is version 1 of a new item now.
    Added(Added),
    /// The file was in the PDM with the same bytes, and this computer had no record of it.
    /// The local file is recorded now as that version, and it is read-only.
    Recorded { item: String, number: u32 },
    /// Nothing was done, for this reason.
    Skipped(String),
    /// The import does not add the file, for this reason.
    Refused(String),
}

/// What an import does with one file, decided before anything changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// The file becomes version 1 of a new item.
    Add,
    /// The file is in the PDM already. Nothing is sent.
    Skip(Skip),
    /// The import does not add the file, for this reason (a sentence for the user).
    Refuse(String),
}

/// Why an import skips a file that is in the PDM already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// An item is at the path, and the local file is the bytes of its version `number`.
    /// `recorded` is false when this computer has no record of the file yet.
    Same { item: String, number: u32, recorded: bool },
    /// An item is at the path, and the local file has other bytes.
    OtherBytes { item: String, number: u32 },
}

/// The plan of one file, and the files that it links that are not in the PDM yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileCheck {
    pub path: ProjectPath,
    pub plan: Plan,
    /// The files under the local root that the file links, at every level, that an add would add first.
    pub links: Vec<ProjectPath>,
}

/// Whether an error stops the whole import. The import stops on these, because every later file
/// would fail the same way.
pub fn stops_run(e: &WorkspaceError) -> bool {
    match e {
        WorkspaceError::Server(ServerError::Unavailable(_) | ServerError::SignInRefused) => true,
        WorkspaceError::AfterAdding { error, .. } => stops_run(error),
        _ => false,
    }
}

/// The paths as text, comma separated.
fn list(paths: &[ProjectPath]) -> String {
    paths.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

impl Workspace<'_> {
    /// The plan of the local file at `path`. The rules, in order:
    ///
    /// 1. No file at the path: refused.
    /// 2. An empty file: refused.
    /// 3. A record for the path: a skip. It is `Same` when the local file holds no edit of the
    ///    user's, else `OtherBytes`.
    /// 4. The server refuses the path, or its project is not on the server: refused. The import
    ///    refuses the files of a top folder with no project.
    /// 5. No record, and an item is at the path: a skip. It is `Same` when the local SHA-256 is
    ///    the item's current SHA-256, else `OtherBytes`. The import skips a file in the PDM with
    ///    other bytes and reports it. It does not add it.
    /// 6. A program has the file open: refused.
    /// 7. A linked design is open, or a linked file is not ready: refused. Else the plan is `Add`,
    ///    with the linked files that an add would add first.
    ///
    /// It reads only. It writes no file, no record and nothing on the server.
    pub fn import_check(&self, path: &ProjectPath) -> Result<FileCheck> {
        let check = |plan: Plan, links: Vec<ProjectPath>| FileCheck { path: path.clone(), plan, links };
        let local = self.local_path(path);
        if !local.is_file() {
            return Ok(check(Plan::Refuse("the file is not on this computer".into()), Vec::new()));
        }
        if std::fs::metadata(&local)?.len() == 0 {
            return Ok(check(Plan::Refuse("the file is empty (0 bytes)".into()), Vec::new()));
        }
        let Some(sha) = self.local_sha(path)? else {
            return Ok(check(Plan::Refuse("the file is not on this computer".into()), Vec::new()));
        };
        if let Some(lf) = self.state.get(path) {
            let skip = if Self::user_edit(lf, &sha) {
                Skip::OtherBytes { item: lf.item.clone(), number: lf.number }
            } else {
                Skip::Same { item: lf.item.clone(), number: lf.number, recorded: true }
            };
            return Ok(check(Plan::Skip(skip), Vec::new()));
        }
        // The refusal texts are those of an add (`path_refusal`), so they stay in one place. The server is asked
        // about the path before the item, because it answers a path with no project with 400, and
        // `find` takes that as an error.
        if let Some(refused) = super::path_refusal(path, self.server.path_check(path)?) {
            return Ok(check(Plan::Refuse(refused.to_string()), Vec::new()));
        }
        if let Some(item) = self.server.find(path)? {
            let number = item.current.number;
            let skip = if sha == item.current.sha256 {
                Skip::Same { item: item.id.clone(), number, recorded: false }
            } else {
                Skip::OtherBytes { item: item.id.clone(), number }
            };
            return Ok(check(Plan::Skip(skip), Vec::new()));
        }
        if let Some(by) = self.open_by(path) {
            return Ok(check(Plan::Refuse(format!("the file is open ({by})")), Vec::new()));
        }
        let plan = self.link_plan(path)?;
        if !plan.open.is_empty() {
            return Ok(check(Plan::Refuse(format!("it links a design that is open: {}", list(&plan.open))), Vec::new()));
        }
        if !plan.changed.is_empty() {
            let text = format!("it links files that are not ready (changed here or on the server): {}", list(&plan.changed));
            return Ok(check(Plan::Refuse(text), Vec::new()));
        }
        Ok(check(Plan::Add, plan.files_to_add()))
    }

    /// The import of the file at `path`. The plan is decided again first, because an earlier file
    /// of the run can change the state. Then the plan is done:
    ///
    /// - `Add`: the file is added with `mode`.
    /// - `Same` with no record: the file is recorded as the item's current version, and it becomes
    ///   read-only. No version is made and no lease is kept.
    /// - `Same` with a record, and `OtherBytes`: nothing is done.
    /// - `Refuse`: nothing is done.
    pub fn import_file(&mut self, path: &ProjectPath, mode: AddMode) -> Result<Imported> {
        let check = self.import_check(path)?;
        match check.plan {
            Plan::Add => self.add_with(path, mode).map(Imported::Added),
            Plan::Skip(Skip::Same { recorded: false, .. }) => {
                let Some(item) = self.server.find(path)? else {
                    return Ok(Imported::Refused("the file is no longer in the PDM, so it is not recorded".into()));
                };
                let sha = self.local_sha(path)?;
                if sha.as_deref() != Some(item.current.sha256.as_str()) {
                    return Ok(Imported::Refused("the file changed during the import, so it is not recorded".into()));
                }
                self.record(path, &item.current, false);
                set_read_only(&self.local_path(path), true)?;
                self.save_state()?;
                Ok(Imported::Recorded { item: item.id.clone(), number: item.current.number })
            }
            Plan::Skip(Skip::Same { recorded: true, number, .. }) => Ok(Imported::Skipped(format!("in the PDM as version {number}"))),
            Plan::Skip(Skip::OtherBytes { number, .. }) => {
                Ok(Imported::Skipped(format!("in the PDM with other bytes (version {number}). The import makes no new version")))
            }
            Plan::Refuse(why) => Ok(Imported::Refused(why)),
        }
    }
}
