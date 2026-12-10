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

/// The agent's data folder: the pipe token, the log, the sign-in file and the folder setup.
///
/// The rule: `PDM_AGENT_DATA_DIR` when it is set and not empty. Else on Windows
/// `%LOCALAPPDATA%\pdm-agent`. Elsewhere `$XDG_DATA_HOME/pdm-agent` when `XDG_DATA_HOME` is set
/// to an absolute path, else `$HOME/.local/share/pdm-agent`. The error names the variable to set.
pub fn default_data_dir() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    data_dir_from(DataDirInputs {
        agent: var("PDM_AGENT_DATA_DIR"),
        local_app_data: var("LOCALAPPDATA"),
        xdg_data_home: var("XDG_DATA_HOME"),
        home: var("HOME"),
        windows: cfg!(windows),
    })
}

/// The values the data folder rule reads, as the environment gives them.
#[derive(Default)]
pub struct DataDirInputs {
    pub agent: Option<std::ffi::OsString>,
    pub local_app_data: Option<std::ffi::OsString>,
    pub xdg_data_home: Option<std::ffi::OsString>,
    pub home: Option<std::ffi::OsString>,
    pub windows: bool,
}

/// [`default_data_dir`]'s rule on given values, so a test can check it without the environment.
pub fn data_dir_from(v: DataDirInputs) -> Result<PathBuf, String> {
    if let Some(dir) = v.agent.filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if v.windows {
        return match v.local_app_data.filter(|d| !d.is_empty()) {
            Some(local) => Ok(PathBuf::from(local).join("pdm-agent")),
            None => Err("LOCALAPPDATA isn't set; set PDM_AGENT_DATA_DIR".into()),
        };
    }
    if let Some(xdg) = v.xdg_data_home.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(xdg.join("pdm-agent"));
    }
    match v.home.map(PathBuf::from) {
        Some(home) => Ok(home.join(".local").join("share").join("pdm-agent")),
        None => Err("HOME isn't set; set PDM_AGENT_DATA_DIR".into()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<std::ffi::OsString> {
        Some(std::ffi::OsString::from(s))
    }

    // The Unix rule reads Unix paths. On Windows, `/x` has no drive, so `is_absolute` is false.
    #[cfg(not(windows))]
    #[test]
    fn the_data_folder_rule_on_unix() {
        let unix = |agent: Option<&str>, xdg: Option<&str>, home: Option<&str>| {
            data_dir_from(DataDirInputs { agent: agent.and_then(os), xdg_data_home: xdg.and_then(os), home: home.and_then(os), ..Default::default() })
        };
        assert_eq!(unix(Some("/var/pdm-test"), Some("/x"), Some("/h")).unwrap(), PathBuf::from("/var/pdm-test"), "the agent variable wins");
        assert_eq!(unix(Some(""), Some("/x"), Some("/h")).unwrap(), PathBuf::from("/x/pdm-agent"), "an empty variable is not set");
        assert_eq!(unix(None, Some("/x"), Some("/h")).unwrap(), PathBuf::from("/x/pdm-agent"));
        assert_eq!(unix(None, Some("relative"), Some("/h")).unwrap(), PathBuf::from("/h/.local/share/pdm-agent"), "a relative XDG_DATA_HOME is ignored");
        assert_eq!(unix(None, Some(""), Some("/h")).unwrap(), PathBuf::from("/h/.local/share/pdm-agent"));
        assert_eq!(unix(None, None, Some("/h")).unwrap(), PathBuf::from("/h/.local/share/pdm-agent"));
        let e = unix(None, None, None).unwrap_err();
        assert!(e.contains("PDM_AGENT_DATA_DIR"), "{e}");
    }

    #[test]
    fn the_data_folder_rule_on_windows() {
        let win = |agent: Option<&str>, local: Option<&str>| {
            data_dir_from(DataDirInputs { agent: agent.and_then(os), local_app_data: local.and_then(os), windows: true, ..Default::default() })
        };
        assert_eq!(win(None, Some(r"C:\Users\pe\AppData\Local")).unwrap(), PathBuf::from(r"C:\Users\pe\AppData\Local").join("pdm-agent"));
        assert_eq!(win(Some(r"D:\pdm"), Some(r"C:\x")).unwrap(), PathBuf::from(r"D:\pdm"));
        let e = win(None, None).unwrap_err();
        assert_eq!(e, "LOCALAPPDATA isn't set; set PDM_AGENT_DATA_DIR");
    }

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
