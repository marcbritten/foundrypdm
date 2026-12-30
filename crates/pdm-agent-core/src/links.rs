//! The files a design file links: read by a connector from the file's bytes, and resolved to project paths.

use crate::paths::ProjectPath;
use crate::server::BomType;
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
    /// The BOM type of these uses. A drawing's source is always `normal`.
    pub bom_type: BomType,
    /// The type word the file holds when the reader does not know it. Such a use counts as `normal`.
    pub unknown_bom_type: Option<String>,
}

/// A connector that reads the links of its design files.
pub trait DesignLinks: Send + Sync {
    /// The file extensions it reads, lower case, without the dot.
    fn extensions(&self) -> Vec<String>;
    /// The links in a file's bytes, components first. A file with no links gives an empty list.
    fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String>;
    /// Whether the design in `bytes` has bodies of its own, besides the designs it links. `None`
    /// when the reader can not tell, or for a file that is not a design.
    fn own_bodies(&self, bytes: &[u8]) -> Option<bool> {
        let _ = bytes;
        None
    }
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

/// Where the file that `child` names really is, after every symlink and junction on the way.
/// `link_target` checks the path text only, so a symlink under the root that points outside
/// passes it. This check follows the link on disk. A symlink to another file under the root is
/// `UnderRoot` with the real file's path, so the link is a link to that file. A missing file,
/// or a dangling symlink, is `UnderRoot(child)` unchanged, so the rules for a missing file apply.
/// On Windows `canonicalize` resolves junctions and gives `\\?\` paths for both the root and the
/// file. `ProjectPath::from_local` compares those paths without the prefix.
pub fn real_target(root: &Path, child: ProjectPath) -> LinkTarget {
    let real = match std::fs::canonicalize(child.to_local(root)) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LinkTarget::UnderRoot(child),
        Err(_) => return LinkTarget::Outside,
    };
    let Ok(canonical_root) = std::fs::canonicalize(root) else {
        return LinkTarget::Outside;
    };
    match ProjectPath::from_local(&canonical_root, &real) {
        Some(p) => LinkTarget::UnderRoot(p),
        None => LinkTarget::Outside,
    }
}

/// Where the real file of `path` is, after every symlink and junction on the way.
/// `Same` means the real file has the same project path as `path` (case does not count).
/// `Under` names another project path under the root. `Outside` gives the canonical path of a
/// file outside the root. `Unknown` gives the error text when the file can't be resolved.
/// On Windows `canonicalize` resolves junctions and gives `\\?\` paths for both the root and the
/// file. `ProjectPath::from_local` compares those paths without the prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RealPath {
    Same,
    Under(ProjectPath),
    Outside(PathBuf),
    Unknown(String),
}

/// The real file of `path`, with `root` the PDM root. See [`RealPath`].
pub fn real_path(root: &Path, path: &ProjectPath) -> RealPath {
    let real = match std::fs::canonicalize(path.to_local(root)) {
        Ok(real) => real,
        Err(e) => return RealPath::Unknown(e.to_string()),
    };
    let canonical_root = match std::fs::canonicalize(root) {
        Ok(canonical_root) => canonical_root,
        Err(e) => return RealPath::Unknown(e.to_string()),
    };
    match ProjectPath::from_local(&canonical_root, &real) {
        Some(p) if p.key() == path.key() => RealPath::Same,
        Some(p) => RealPath::Under(p),
        None => RealPath::Outside(real),
    }
}

/// The path as text for a message. On Windows `canonicalize` adds a `\\?\` prefix. This removes
/// it, and `\\?\UNC\srv\share` becomes `\\srv\share`.
pub fn shown_path(p: &Path) -> String {
    let text = p.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => text,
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

    /// Writes `bytes` at `rel` under `root`, making its folder.
    fn put(root: &Path, rel: &str, bytes: &[u8]) {
        let file = pp(rel).to_local(root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    #[test]
    fn a_plain_file_under_the_root_is_under_the_root() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Job/plain.lk", b"x");
        assert_eq!(real_target(root.path(), pp("Job/plain.lk")), under("Job/plain.lk"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_under_the_root_to_a_file_outside_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "far.lk", b"x");
        let ext = pp("Job/ext.lk").to_local(root.path());
        std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path().join("far.lk"), &ext).unwrap();
        assert_eq!(real_target(root.path(), pp("Job/ext.lk")), LinkTarget::Outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_under_the_root_to_a_file_under_the_root_is_the_real_file() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Lib/bolt.lk", b"x");
        let alias = pp("Job/alias.lk").to_local(root.path());
        std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(pp("Lib/bolt.lk").to_local(root.path()), &alias).unwrap();
        assert_eq!(real_target(root.path(), pp("Job/alias.lk")), under("Lib/bolt.lk"));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_through_a_folder_symlink_to_a_folder_outside_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "far.lk", b"x");
        let ext = pp("Job/ext").to_local(root.path());
        std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path(), &ext).unwrap();
        assert_eq!(real_target(root.path(), pp("Job/ext/far.lk")), LinkTarget::Outside);
    }

    #[test]
    fn a_missing_file_under_the_root_is_under_the_root_unchanged() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(real_target(root.path(), pp("Job/none.lk")), under("Job/none.lk"));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_under_the_root_is_under_the_root_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let dangling = pp("Job/dangling.lk").to_local(root.path());
        std::fs::create_dir_all(dangling.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path().join("nowhere.lk"), &dangling).unwrap();
        assert_eq!(real_target(root.path(), pp("Job/dangling.lk")), under("Job/dangling.lk"));
    }

    #[cfg(unix)]
    #[test]
    fn a_root_reached_through_a_symlink_gives_the_same_project_path() {
        let real = tempfile::tempdir().unwrap();
        put(real.path(), "Job/plain.lk", b"x");
        let holder = tempfile::tempdir().unwrap();
        let link_root = holder.path().join("pdm");
        std::os::unix::fs::symlink(real.path(), &link_root).unwrap();
        assert_eq!(real_target(&link_root, pp("Job/plain.lk")), under("Job/plain.lk"));
    }

    /// Makes a junction at `link` to the folder `target` with `mklink /J`, which needs no admin
    /// rights. The paths go to cmd as they are, in quotes.
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        use std::os::windows::process::CommandExt;
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .raw_arg(format!("mklink /J \"{}\" \"{}\"", link.display(), target.display()))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J {} {}: {status}", link.display(), target.display());
    }

    #[cfg(windows)]
    #[test]
    fn a_child_through_a_junction_to_a_folder_outside_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "far.lk", b"x");
        junction(&pp("Job/ext").to_local(root.path()), outside.path());
        assert_eq!(real_target(root.path(), pp("Job/ext/far.lk")), LinkTarget::Outside);
    }

    #[cfg(windows)]
    #[test]
    fn a_child_through_a_junction_to_a_folder_under_the_root_is_the_real_file() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Lib/bolt.lk", b"x");
        junction(&pp("Job/lib").to_local(root.path()), &root.path().join("Lib"));
        assert_eq!(real_target(root.path(), pp("Job/lib/bolt.lk")), under("Lib/bolt.lk"));
    }

    #[cfg(windows)]
    #[test]
    fn a_root_reached_through_a_junction_gives_the_same_project_path() {
        let real = tempfile::tempdir().unwrap();
        put(real.path(), "Job/plain.lk", b"x");
        let holder = tempfile::tempdir().unwrap();
        let link_root = holder.path().join("pdm");
        junction(&link_root, real.path());
        assert_eq!(real_target(&link_root, pp("Job/plain.lk")), under("Job/plain.lk"));
    }

    #[test]
    fn real_path_of_a_plain_file_is_same() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Job/plain.lk", b"x");
        assert_eq!(real_path(root.path(), &pp("Job/plain.lk")), RealPath::Same);
    }

    #[cfg(unix)]
    #[test]
    fn real_path_of_a_symlink_to_a_file_under_the_root_is_under() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Lib/bolt.lk", b"x");
        let alias = pp("Job/alias.lk").to_local(root.path());
        std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(pp("Lib/bolt.lk").to_local(root.path()), &alias).unwrap();
        assert_eq!(real_path(root.path(), &pp("Job/alias.lk")), RealPath::Under(pp("Lib/bolt.lk")));
    }

    #[cfg(unix)]
    #[test]
    fn real_path_of_a_symlink_to_a_file_outside_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "far.lk", b"x");
        let ext = pp("Job/ext.lk").to_local(root.path());
        std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path().join("far.lk"), &ext).unwrap();
        let real = std::fs::canonicalize(outside.path().join("far.lk")).unwrap();
        assert_eq!(real_path(root.path(), &pp("Job/ext.lk")), RealPath::Outside(real));
    }

    #[test]
    fn shown_path_removes_the_windows_prefix() {
        assert_eq!(shown_path(Path::new(r"\\?\C:\Lib\far.txt")), r"C:\Lib\far.txt");
        assert_eq!(shown_path(Path::new(r"\\?\UNC\srv\share\a.txt")), r"\\srv\share\a.txt");
        assert_eq!(shown_path(Path::new("/home/a.txt")), "/home/a.txt");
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
