//! Paths inside the local root, in one spelling.
//!
//! The server stores each file at a **project path**: relative to the local root, `/`-separated
//! (`Project A/Bracket.sc`). The same file reaches the agent spelled many ways: `C:\PDM\...` from
//! the folder watcher, `C:/PDM/...` from SolidCraft's channel, `\\?\C:\PDM\...` from a canonical
//! path, in any letter case on Windows. [`ProjectPath::from_local`] turns all of them into one
//! project path, and [`ProjectPath::key`] gives the key the agent's state is looked up by.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, Path, PathBuf, Prefix};

/// A file's place in the project tree, as the server stores it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProjectPath(String);

impl ProjectPath {
    /// A project path from text. `\` and `/` both separate folders. Refused: empty, absolute,
    /// a drive, `.` or `..`, an empty folder name, a name ending in a space or a dot (Windows
    /// can't keep those).
    pub fn new(text: &str) -> Result<ProjectPath, String> {
        if text.starts_with('/') || text.starts_with('\\') || text.contains(':') {
            return Err(format!("`{text}` must be relative to the local root, with no drive"));
        }
        let mut parts = Vec::new();
        for part in text.split(['/', '\\']) {
            if part.is_empty() || part == "." || part == ".." {
                return Err(format!("`{text}` has an empty, `.` or `..` part"));
            }
            // A control character could also reshape a message that shows the path.
            if part.chars().any(char::is_control) {
                return Err(format!("`{}` has a control character", text.escape_debug()));
            }
            if part.ends_with(' ') || part.ends_with('.') {
                return Err(format!("`{text}`: the name `{part}` ends in a space or a dot"));
            }
            parts.push(part);
        }
        if parts.is_empty() {
            return Err("an empty project path".into());
        }
        Ok(ProjectPath(parts.join("/")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The key the agent's state uses: lower case on Windows and macOS, whose file systems ignore
    /// letter case; as written elsewhere.
    pub fn key(&self) -> String {
        if cfg!(any(windows, target_os = "macos")) { self.0.to_lowercase() } else { self.0.clone() }
    }

    /// The file's name, `Bracket.sc`.
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The file's name without its extension, `Bracket`.
    pub fn stem(&self) -> &str {
        let name = self.file_name();
        match name.rfind('.') {
            Some(i) if i > 0 => &name[..i],
            _ => name,
        }
    }

    /// The file under `root`.
    pub fn to_local(&self, root: &Path) -> PathBuf {
        self.0.split('/').fold(root.to_path_buf(), |p, part| p.join(part))
    }

    /// The project path of `file` under `root`, whatever its spelling. `None` when it isn't under
    /// `root`, or is `root` itself.
    pub fn from_local(root: &Path, file: &Path) -> Option<ProjectPath> {
        let root = plain_components(root);
        let file = plain_components(file);
        if file.len() <= root.len() || !root.iter().zip(&file).all(|(a, b)| same_name(a, b)) {
            return None;
        }
        ProjectPath::new(&file[root.len()..].join("/")).ok()
    }
}

impl fmt::Display for ProjectPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ProjectPath {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        ProjectPath::new(&s)
    }
}

impl From<ProjectPath> for String {
    fn from(p: ProjectPath) -> String {
        p.0
    }
}

/// Whether two paths name the same file, whatever their spelling (no file system access).
pub fn same_file(a: &Path, b: &Path) -> bool {
    let (a, b) = (plain_components(a), plain_components(b));
    a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| same_name(x, y))
}

fn same_name(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) { a.to_lowercase() == b.to_lowercase() } else { a == b }
}

/// A path as plain parts: the drive as `c:`, then each folder, with `\\?\` prefixes, separators,
/// `.` parts and the root marker taken out. `..` is kept, so it can't match a real folder.
fn plain_components(p: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for c in p.components() {
        match c {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => out.push(format!("{}:", (d as char).to_ascii_lowercase())),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    out.push(format!("//{}/{}", server.to_string_lossy(), share.to_string_lossy()))
                }
                _ => out.push(prefix.as_os_str().to_string_lossy().to_string()),
            },
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => out.push("..".into()),
            Component::Normal(n) => out.push(n.to_string_lossy().to_string()),
        }
    }
    out
}

/// `path` with every `/` turned into `\`, for explorer.exe: it opens Documents in place of a
/// path with `/` in it. A path that is not UTF-8 keeps its other characters as they are.
#[cfg(windows)]
pub fn for_explorer(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| if c == u16::from(b'/') { u16::from(b'\\') } else { c })
        .collect();
    PathBuf::from(OsString::from_wide(&wide))
}

/// A path as a person reads it: on Windows with `\` separators only.
#[cfg(windows)]
pub fn for_display(path: &Path) -> String {
    for_explorer(path).display().to_string()
}

/// A path as a person reads it: on Windows with `\` separators only.
#[cfg(not(windows))]
pub fn for_display(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn project_paths_are_checked_and_normalised() {
        assert_eq!(ProjectPath::new("Project A\\Sub/Bracket.sc").unwrap().as_str(), "Project A/Sub/Bracket.sc");
        for bad in ["", "/abs.sc", "\\abs.sc", "C:/x.sc", "a//b.sc", "a/./b.sc", "a/../b.sc", "trailing. /x.sc", "x.sc.", "a\nb.sc", "tab\there.sc"] {
            assert!(ProjectPath::new(bad).is_err(), "{bad:?} should be refused");
        }
        let p = ProjectPath::new("Project A/Bracket.v2.sc").unwrap();
        assert_eq!((p.file_name(), p.stem()), ("Bracket.v2.sc", "Bracket.v2"));
        assert_eq!(ProjectPath::new(".hidden").unwrap().stem(), ".hidden");
    }

    #[cfg(windows)]
    #[test]
    fn every_windows_spelling_gives_one_project_path() {
        let root = Path::new(r"C:\PDM");
        let want = ProjectPath::new("Project A/Bracket.sc").unwrap();
        for file in [r"C:\PDM\Project A\Bracket.sc", "C:/PDM/Project A/Bracket.sc", r"\\?\C:\PDM\Project A\Bracket.sc", r"c:\pdm\Project A\Bracket.sc"] {
            assert_eq!(ProjectPath::from_local(root, Path::new(file)).as_ref(), Some(&want), "{file}");
        }
        assert_eq!(ProjectPath::from_local(root, Path::new(r"C:\PDM")), None);
        assert_eq!(ProjectPath::from_local(root, Path::new(r"C:\PDM2\x.sc")), None);
        assert_eq!(ProjectPath::from_local(root, Path::new(r"C:\PDM\..\x.sc")), None);
        assert_eq!(want.key(), "project a/bracket.sc");
        assert!(same_file(Path::new("C:/PDM/A.SC"), Path::new(r"\\?\c:\pdm\a.sc")));
        assert!(!same_file(Path::new("C:/PDM/A.sc"), Path::new("C:/PDM/B.sc")));
    }

    #[cfg(windows)]
    #[test]
    fn explorer_paths_use_backslashes_only() {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        assert_eq!(for_explorer(Path::new("C:/a/b")).to_str(), Some(r"C:\a\b"));
        assert_eq!(for_explorer(Path::new(r"C:/a\b/c")).to_str(), Some(r"C:\a\b\c"));
        assert_eq!(for_explorer(Path::new(r"C:\a\b")).to_str(), Some(r"C:\a\b"));
        assert_eq!(for_explorer(Path::new("//server/share/x")).to_str(), Some(r"\\server\share\x"));
        let lone = OsString::from_wide(&[0x43, 0x3A, 0x2F, 0xD800]);
        let out = for_explorer(Path::new(&lone));
        let wide: Vec<u16> = out.as_os_str().encode_wide().collect();
        assert_eq!(wide, vec![0x43, 0x3A, 0x5C, 0xD800]);
    }

    #[test]
    fn round_trip_through_the_local_root() {
        let root = std::env::temp_dir().join("pdm-root");
        let p = ProjectPath::new("Project A/Bracket.sc").unwrap();
        assert_eq!(ProjectPath::from_local(&root, &p.to_local(&root)), Some(p));
    }

    #[cfg(windows)]
    #[test]
    fn display_paths_use_backslashes_only() {
        assert_eq!(for_display(Path::new("C:/a/b\\c")), r"C:\a\b\c");
    }
}
