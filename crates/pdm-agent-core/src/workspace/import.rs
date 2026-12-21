//! The plan of an import, for one file: what an add would do, decided before anything changes.
//!
//! [`Workspace::import_check`] reads only. It writes no file, no record and nothing on the server.

use super::{Result, Workspace, WorkspaceError};
use crate::paths::ProjectPath;
use crate::server::{PathCheck, ServerError};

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
    matches!(e, WorkspaceError::Server(ServerError::Unavailable(_) | ServerError::SignInRefused))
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
    /// 4. No record, and an item is at the path: a skip. It is `Same` when the local SHA-256 is
    ///    the item's current SHA-256, else `OtherBytes`. The import skips a file in the PDM with
    ///    other bytes and reports it. It does not add it.
    /// 5. The server refuses the path, or its project is not on the server: refused. The import
    ///    refuses the files of a top folder with no project.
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
        if let Some(item) = self.server.find(path)? {
            let number = item.current.number;
            let skip = if sha == item.current.sha256 {
                Skip::Same { item: item.id.clone(), number, recorded: false }
            } else {
                Skip::OtherBytes { item: item.id.clone(), number }
            };
            return Ok(check(Plan::Skip(skip), Vec::new()));
        }
        match self.server.path_check(path)? {
            PathCheck::Ok => {}
            PathCheck::NoProject(project) => {
                let text = WorkspaceError::NoProject { path: path.clone(), project }.to_string();
                return Ok(check(Plan::Refuse(text), Vec::new()));
            }
            PathCheck::Refused(why) => {
                let text = WorkspaceError::PathRefused { path: path.clone(), why }.to_string();
                return Ok(check(Plan::Refuse(text), Vec::new()));
            }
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
}
