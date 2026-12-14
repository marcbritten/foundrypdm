//! The files a design file links: read by a connector from the file's bytes, and resolved to project paths.

use crate::paths::ProjectPath;
use std::path::{Component, Path, PathBuf};

/// One link a file holds: the path as the file keeps it, whether a drawing names it (a
/// drawing's source) rather than a component, and how many times the file uses it. A drawing's
/// source counts once. A count of 0 counts as 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLink {
    pub path: String,
    pub from_drawing: bool,
    /// How many times the file uses the link (a component's placements). 0 counts as 1.
    pub count: u32,
}

/// A connector that reads the links of its design files.
pub trait DesignLinks: Send + Sync {
    /// The file extensions it reads, lower case, without the dot.
    fn extensions(&self) -> Vec<String>;
    /// The links in a file's bytes, components first. A file with no links gives an empty list.
    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String>;
}

/// Where a link's path points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// A file under the PDM root.
    UnderRoot(ProjectPath),
    /// A file outside the root, or a path the agent can't read.
    Outside,
}

/// Where `text`, a link path held by the file at `file`, points. `root` is the PDM root.
pub fn link_target(root: &Path, file: &ProjectPath, text: &str) -> LinkTarget {
    if text.is_empty() || text.chars().any(char::is_control) {
        return LinkTarget::Outside;
    }
    if is_whole(text) {
        return whole_target(root, text);
    }
    relative_target(file, text)
}

/// A whole path: starts with `/` or `\`, or with a drive letter and `:`.
fn is_whole(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.starts_with('/') || text.starts_with('\\') || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn whole_target(root: &Path, text: &str) -> LinkTarget {
    // A Windows path read on another system is not absolute here, so it is outside.
    if !Path::new(text).is_absolute() {
        return LinkTarget::Outside;
    }
    // Resolve `.` and `..` here, so that `..` cannot climb past the root by accident.
    let mut base = String::new();
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(text).components() {
        match c {
            Component::Prefix(_) | Component::RootDir => base.push_str(&c.as_os_str().to_string_lossy()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return LinkTarget::Outside;
                }
            }
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
        }
    }
    let resolved: PathBuf = PathBuf::from(format!("{base}{}", parts.join("/")));
    match ProjectPath::from_local(root, &resolved) {
        Some(p) => LinkTarget::UnderRoot(p),
        None => LinkTarget::Outside,
    }
}

fn relative_target(file: &ProjectPath, text: &str) -> LinkTarget {
    // The folder parts of the file: its project path without the file name.
    let mut parts: Vec<&str> = file.as_str().split('/').collect();
    parts.pop();
    for part in text.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return LinkTarget::Outside;
                }
            }
            other => parts.push(other),
        }
    }
    match ProjectPath::new(&parts.join("/")) {
        Ok(p) => LinkTarget::UnderRoot(p),
        Err(_) => LinkTarget::Outside,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn pp(s: &str) -> ProjectPath {
        ProjectPath::new(s).unwrap()
    }

    fn under(s: &str) -> LinkTarget {
        LinkTarget::UnderRoot(pp(s))
    }

    #[test]
    fn relative_paths_resolve_from_the_folder_of_the_file() {
        let root = Path::new("/pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "plate.sc"), under("Job/plate.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "../Lib/bolt.sc"), under("Lib/bolt.sc"));
        assert_eq!(link_target(root, &pp("Job/drawings/plate.scdwg"), "../plate.sc"), under("Job/plate.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "./a/./b.sc"), under("Job/a/b.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "a\\b.sc"), under("Job/a/b.sc"));
    }

    #[test]
    fn relative_paths_that_leave_the_root_are_outside() {
        let root = Path::new("/pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "../../x.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("asm.sc"), "../x.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "S:\\Library\\bolt.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "\\\\server\\share\\bolt.sc"), LinkTarget::Outside);
    }

    #[cfg(unix)]
    #[test]
    fn whole_paths_under_the_root_are_project_paths() {
        let root = Path::new("/pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/pdm/Lib/bolt.sc"), under("Lib/bolt.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/pdm/Job/../Lib/bolt.sc"), under("Lib/bolt.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/mnt/lib/bolt.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/pdm/../etc/bolt.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/pdm"), LinkTarget::Outside);
    }

    #[cfg(windows)]
    #[test]
    fn whole_paths_under_the_root_are_project_paths() {
        let root = Path::new("C:\\pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "C:\\pdm\\Lib\\bolt.sc"), under("Lib/bolt.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "C:\\pdm\\Job\\..\\Lib\\bolt.sc"), under("Lib/bolt.sc"));
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "S:\\Library\\bolt.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "\\\\server\\share\\bolt.sc"), LinkTarget::Outside);
    }

    #[cfg(unix)]
    #[test]
    fn windows_whole_paths_are_outside_on_unix() {
        let root = Path::new("/pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "S:\\Library\\bolt.sc"), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "\\\\server\\share\\bolt.sc"), LinkTarget::Outside);
    }

    #[cfg(windows)]
    #[test]
    fn unix_whole_paths_are_outside_on_windows() {
        let root = Path::new("C:\\pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "/pdm/Lib/bolt.sc"), LinkTarget::Outside);
    }

    #[test]
    fn empty_and_control_text_are_outside() {
        let root = Path::new("/pdm");
        assert_eq!(link_target(root, &pp("Job/asm.sc"), ""), LinkTarget::Outside);
        assert_eq!(link_target(root, &pp("Job/asm.sc"), "a\nb.sc"), LinkTarget::Outside);
    }
}
