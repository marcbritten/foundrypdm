//! The plain-files connector: any file type, opened with its default program (or a named one).
//!
//! It drives nothing inside the program. Files it handles still get checked in and out, watched
//! and hashed like any other; this connector only opens them for the user.

use crate::config::ConnectorConfig;
use crate::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, Operation, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct FilesConnector {
    info: ConnectorInfo,
    /// Open with this program instead of the default one.
    program: Option<PathBuf>,
}

impl FilesConnector {
    pub fn from_config(config: &ConnectorConfig) -> FilesConnector {
        FilesConnector {
            info: ConnectorInfo { id: config.id.clone(), kind: config.kind.name().into(), extensions: config.effective_extensions() },
            program: config.program.clone(),
        }
    }

    /// The command that would open `path`.
    pub fn open_command(&self, path: &Path) -> Command {
        match &self.program {
            Some(program) => {
                let mut c = Command::new(program);
                c.arg(path);
                c
            }
            None => default_open_command(path),
        }
    }
}

#[cfg(windows)]
fn default_open_command(path: &Path) -> Command {
    // Explorer opens a file with its default program, with no shell parsing of the path. The path
    // gets `\` separators first, because Explorer does not accept `/`.
    let mut c = Command::new("explorer.exe");
    c.arg(crate::paths::for_explorer(path));
    c
}

#[cfg(target_os = "macos")]
fn default_open_command(path: &Path) -> Command {
    let mut c = Command::new("open");
    c.arg(path);
    c
}

#[cfg(all(unix, not(target_os = "macos")))]
fn default_open_command(path: &Path) -> Command {
    let mut c = Command::new("xdg-open");
    c.arg(path);
    c
}

impl Connector for FilesConnector {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }

    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::Open].into_iter().collect()
    }

    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        if read_only {
            return Err(ConnectorError::Unsupported(
                Operation::OpenReadOnly,
                "a plain file opens as its program decides; the agent keeps it read-only with the file attribute".into(),
            ));
        }
        if !path.is_file() {
            return Err(ConnectorError::Failed(format!("{} isn't a file", path.display())));
        }
        self.open_command(path).spawn().map(|_| ()).map_err(|e| ConnectorError::Failed(format!("couldn't open {}: {e}", path.display())))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    fn connector(extra: &str) -> FilesConnector {
        let c = AgentConfig::from_toml(&format!("[[connector]]\nid = \"drawings\"\nkind = \"files\"\nextensions = [\"pdf\"]\n{extra}")).unwrap();
        FilesConnector::from_config(&c.connectors[0])
    }

    #[test]
    fn opens_with_a_named_program_or_the_default() {
        let c = connector("program = \"C:/Tools/viewer.exe\"\n");
        let cmd = c.open_command(Path::new("C:/PDM/A.pdf"));
        assert_eq!(cmd.get_program(), "C:/Tools/viewer.exe");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), vec!["C:/PDM/A.pdf"]);

        let c = connector("");
        let cmd = c.open_command(Path::new("C:/PDM/A & B.pdf"));
        // On Windows the separators become `\` first, for explorer.exe.
        let want = if cfg!(windows) { r"C:\PDM\A & B.pdf" } else { "C:/PDM/A & B.pdf" };
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), vec![want], "the path is one argument, never shell text");
    }

    #[test]
    fn read_only_and_missing_files_are_refused_without_starting_anything() {
        let mut c = connector("program = \"C:/does/not/exist.exe\"\n");
        assert!(matches!(c.open(Path::new("x.pdf"), true), Err(ConnectorError::Unsupported(Operation::OpenReadOnly, _))));
        assert!(matches!(c.open(Path::new("C:/no/such/file.pdf"), false), Err(ConnectorError::Failed(_))));
        assert_eq!(c.operations(), [Operation::Open].into_iter().collect());
        assert_eq!(c.info().extensions, vec!["pdf"]);
    }
}
