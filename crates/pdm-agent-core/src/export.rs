//! Files a program or an add-in exports, each with a sidecar file beside it, and their automatic check-in.
//!
//! An export connector is a program (or an add-in in it) that writes an export, such as a STEP
//! file, and then a small JSON sidecar file beside it. The sidecar names the export's SHA-256 and
//! the design. The agent reads it and does four things:
//! - A save counts as complete only when the sidecar names the file's SHA-256. This is the saved check.
//! - A check-in refuses a file whose sidecar names another design. This is the design check.
//! - A check-in note names the program's own version of the design.
//! - With `auto_checkin` on, the always-running agent checks in a complete save on its own.
//!
//! The sidecar stays on this computer. The agent does not check it in. At each new version, the
//! agent keeps the sidecar's design and version as item properties `export.<field>` (see
//! [`property_key`]). The design check on another computer reads them.

use crate::config::{ConnectorConfig, SidecarConfig};
use crate::connector::{Connector, ConnectorInfo, ConnectorStatus, Operation, Result, extension_of};
use crate::files::FilesConnector;
use crate::hash::sha256_file;
use crate::paths::ProjectPath;
use crate::registry::Registry;
use crate::workspace::{CheckIn, Workspace, WorkspaceError};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The largest sidecar file the agent reads.
pub const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// How long an export file must keep the same content before the automatic check-in.
pub const EXPORT_QUIET: Duration = Duration::from_secs(2);
/// How long the agent waits for a sidecar that names the file's content, before it stops and tells the user.
pub const SIDECAR_WAIT: Duration = Duration::from_secs(60);

/// The item property that keeps the sidecar field `field` in the PDM: `export.<field>`.
pub fn property_key(field: &str) -> String {
    format!("export.{field}")
}

/// A sidecar value as an item property: a whole number stays a number, other text stays text.
pub fn property_value(text: &str) -> Value {
    match text.parse::<i64>() {
        Ok(n) => Value::from(n),
        Err(_) => Value::from(text),
    }
}

/// The text of an item property that names a design: a non-empty string as is, a number as its digits.
pub fn property_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// What the agent needs to read the sidecar of one export type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidecarSpec {
    /// The export file types it is for, lower case, no dot.
    pub extensions: Vec<String>,
    pub suffix: String,
    pub format: Option<String>,
    pub sha256_field: String,
    pub design_field: Option<String>,
    pub version_field: Option<String>,
}

/// What the agent found when it read a sidecar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidecarRead {
    /// The sidecar names this content. The design and the version are the configured fields, as text.
    Matches { design: Option<String>, version: Option<String> },
    /// No sidecar file is there.
    Missing,
    /// The sidecar names other content: an older export, or a file changed after its export.
    Stale,
    /// It does not read, and why.
    Unreadable(String),
}

/// The file name of `file`, lossy, or empty when it has none.
fn file_name_text(file: &Path) -> String {
    file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl SidecarSpec {
    /// The sidecar settings of an export connector, or `None` when it has none.
    pub fn from_config(c: &ConnectorConfig) -> Option<SidecarSpec> {
        let s: &SidecarConfig = c.sidecar.as_ref()?;
        Some(SidecarSpec {
            extensions: c.effective_extensions(),
            suffix: s.suffix.clone(),
            format: s.format.clone(),
            sha256_field: s.sha256_field.clone(),
            design_field: s.design_field.clone(),
            version_field: s.version_field.clone(),
        })
    }

    /// Whether `file` is one of this export type, by its extension.
    pub fn handles(&self, file: &Path) -> bool {
        extension_of(file).is_some_and(|e| self.extensions.contains(&e))
    }

    /// The sidecar of `file`: the same folder, with the suffix added to the file name.
    pub fn path_for(&self, file: &Path) -> PathBuf {
        file.with_file_name(format!("{}{}", file_name_text(file), self.suffix))
    }

    /// The sidecar's file name only, for messages.
    pub fn file_name_for(&self, file: &Path) -> String {
        format!("{}{}", file_name_text(file), self.suffix)
    }

    /// Read the sidecar of `file`, and say whether it names content with the hash `file_sha256`.
    pub fn read(&self, file: &Path, file_sha256: &str) -> SidecarRead {
        if self.sha256_field.is_empty() {
            return SidecarRead::Unreadable("the connector has no sidecar settings".into());
        }
        let path = self.path_for(file);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SidecarRead::Missing,
            Err(e) => return SidecarRead::Unreadable(e.to_string()),
        };
        if meta.len() > MAX_SIDECAR_BYTES {
            return SidecarRead::Unreadable("it is larger than 1 MiB".into());
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => return SidecarRead::Unreadable(e.to_string()),
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return SidecarRead::Unreadable(format!("it is not JSON: {e}")),
        };
        let Some(object) = value.as_object() else {
            return SidecarRead::Unreadable("it is not a JSON object".into());
        };
        if let Some(want) = &self.format {
            let got = object.get("format");
            if got.and_then(Value::as_str) != Some(want.as_str()) {
                let shown = got.map(|v| v.to_string()).unwrap_or_else(|| "missing".into());
                return SidecarRead::Unreadable(format!("its format is {shown}, not {want}"));
            }
        }
        let Some(sha) = object.get(self.sha256_field.as_str()).and_then(Value::as_str) else {
            return SidecarRead::Unreadable(format!("it has no text field {}", self.sha256_field));
        };
        if !sha.eq_ignore_ascii_case(file_sha256) {
            return SidecarRead::Stale;
        }
        // A configured field's value as text: a non-empty string as is, a number as its digits.
        let text = |field: &Option<String>| -> Option<String> {
            let name = field.as_deref()?;
            match object.get(name)? {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }
        };
        SidecarRead::Matches { design: text(&self.design_field), version: text(&self.version_field) }
    }
}

/// An `export` connector: it opens its files as a `files` connector does, and reads their sidecars.
pub struct ExportConnector {
    files: FilesConnector,
    sidecar: SidecarSpec,
    auto_checkin: bool,
}

impl ExportConnector {
    /// The connector for an `export` configuration. An unchecked configuration with no sidecar
    /// settings gets a spec whose hash field is empty, so every read says it is unreadable.
    pub fn from_config(c: &ConnectorConfig) -> ExportConnector {
        let sidecar = SidecarSpec::from_config(c).unwrap_or_else(|| SidecarSpec {
            extensions: c.effective_extensions(),
            suffix: String::new(),
            format: None,
            sha256_field: String::new(),
            design_field: None,
            version_field: None,
        });
        ExportConnector { files: FilesConnector::from_config(c), sidecar, auto_checkin: c.auto_checkin }
    }
}

impl Connector for ExportConnector {
    fn info(&self) -> &ConnectorInfo {
        self.files.info()
    }

    fn operations(&mut self) -> BTreeSet<Operation> {
        [Operation::Open].into_iter().collect()
    }

    fn status(&mut self) -> ConnectorStatus {
        ConnectorStatus::Ready
    }

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        self.files.open(path, read_only)
    }

    fn sidecar(&self) -> Option<SidecarSpec> {
        Some(self.sidecar.clone())
    }

    fn auto_checkin(&self) -> bool {
        self.auto_checkin
    }
}

/// Saved export files that wait for their automatic check-in.
#[derive(Debug, Default)]
pub struct PendingExports {
    waiting: HashMap<PathBuf, Waiting>,
}

/// One waiting file. `since` is its last save or retry. `first` is when its wait began.
#[derive(Clone, Debug)]
struct Waiting {
    sha256: String,
    since: Instant,
    first: Instant,
}

/// A file whose content stayed the same for the quiet time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueExport {
    pub path: PathBuf,
    pub sha256: String,
    pub first: Instant,
}

impl PendingExports {
    /// A save of `path` with this content. It starts the wait again, also when the file waited before.
    pub fn saved(&mut self, path: PathBuf, sha256: String, now: Instant) {
        self.waiting.insert(path, Waiting { sha256, since: now, first: now });
    }

    /// Put back a file that is not ready yet. A newer save of it, already in the list, wins.
    pub fn wait_again(&mut self, due: DueExport, now: Instant) {
        self.waiting.entry(due.path).or_insert(Waiting { sha256: due.sha256, since: now, first: due.first });
    }

    /// Forget a file that went away.
    pub fn removed(&mut self, path: &Path) {
        self.waiting.remove(path);
    }

    /// The files quiet for `quiet` since their last save or retry, in path order. They leave the list.
    pub fn due(&mut self, now: Instant, quiet: Duration) -> Vec<DueExport> {
        let mut paths: Vec<PathBuf> =
            self.waiting.iter().filter(|(_, w)| now.saturating_duration_since(w.since) >= quiet).map(|(p, _)| p.clone()).collect();
        paths.sort();
        paths
            .into_iter()
            .filter_map(|path| {
                let w = self.waiting.remove(&path)?;
                Some(DueExport { path, sha256: w.sha256, first: w.first })
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }
}

/// What the automatic check-in did with one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoCheckIn {
    /// A new version. This user still holds the check-out.
    CheckedIn { path: ProjectPath, number: u32 },
    /// The file is the same as its recorded version, for example after a check-out. Nothing was sent.
    Unchanged(ProjectPath),
    /// A new item, version 1, checked out to this user.
    Added { path: ProjectPath, item: String },
    /// Not ready: the sidecar does not name this content yet, or the file changed again.
    Wait(String),
    /// Nothing done on purpose, and why, for the user.
    Skipped { path: ProjectPath, why: String },
    /// It failed, and why.
    Failed { path: ProjectPath, why: String },
    /// Not a file for the automatic check-in (outside the local root, or no connector with `auto_checkin`).
    Ignored(String),
}

/// Check in one saved export file on its own, or add a new one and check it out.
pub fn auto_check_in(ws: &mut Workspace<'_>, registry: &mut Registry, file: &Path, sha256: &str) -> AutoCheckIn {
    let Some(path) = ProjectPath::from_local(ws.root(), file) else {
        return AutoCheckIn::Ignored("it is not under the local root".into());
    };
    let spec = match registry.for_path(file) {
        Some(c) if c.auto_checkin() => match c.sidecar() {
            Some(spec) => spec,
            None => return AutoCheckIn::Ignored("its connector has no sidecar settings".into()),
        },
        Some(_) => return AutoCheckIn::Ignored("its connector does not check in on its own".into()),
        None => return AutoCheckIn::Ignored("no connector handles this file type".into()),
    };
    let actual = match sha256_file(file) {
        Ok((hash, _)) => hash,
        Err(e) => return AutoCheckIn::Wait(e.to_string()),
    };
    if !actual.eq_ignore_ascii_case(sha256) {
        return AutoCheckIn::Wait("it changed again".into());
    }
    // The content of its recorded version: the agent wrote it (a check-out, a download), not the program.
    if ws.state().get(&path).is_some_and(|lf| lf.sha256.eq_ignore_ascii_case(&actual)) {
        return AutoCheckIn::Unchanged(path);
    }
    match spec.read(file, &actual) {
        SidecarRead::Matches { .. } => {}
        SidecarRead::Missing => return AutoCheckIn::Wait("no sidecar file is beside it yet".into()),
        SidecarRead::Stale => return AutoCheckIn::Wait("its sidecar file is for other content".into()),
        SidecarRead::Unreadable(why) => {
            return AutoCheckIn::Failed { path, why: format!("its sidecar file does not read ({why})") };
        }
    }
    match ws.state().get(&path).cloned() {
        Some(lf) if lf.checked_out => match ws.check_in(&path, registry, &mut |_, _| false, true) {
            Ok(CheckIn::NewVersion(v)) => AutoCheckIn::CheckedIn { path, number: v.number },
            Ok(CheckIn::Unchanged) => AutoCheckIn::Unchanged(path),
            Err(WorkspaceError::NotConfirmedSaved { .. }) => AutoCheckIn::Wait("the save is not complete yet".into()),
            Err(e) => AutoCheckIn::Failed { path, why: e.to_string() },
        },
        Some(_) => AutoCheckIn::Skipped {
            path,
            why: "it is in the PDM, but you do not hold its check-out. Check it out, then save again.".into(),
        },
        None => match ws.server().find(&path) {
            Err(e) => AutoCheckIn::Failed { path, why: e.to_string() },
            Ok(Some(_)) => AutoCheckIn::Skipped {
                path,
                why: "it is in the PDM, but this computer has no record of it. Check it out, then save again.".into(),
            },
            Ok(None) => match ws.add(&path) {
                Err(e) => AutoCheckIn::Failed { path, why: e.to_string() },
                Ok(item) => match ws.check_out(&path) {
                    Err(e) => AutoCheckIn::Failed {
                        path,
                        why: format!("it is in the PDM as version 1, but the check-out failed: {e}"),
                    },
                    Ok(_) => AutoCheckIn::Added { path, item: item.id },
                },
            },
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    fn spec() -> SidecarSpec {
        SidecarSpec {
            extensions: vec!["step".into()],
            suffix: ".fusion.json".into(),
            format: Some("pdm-sidecar/1".into()),
            sha256_field: "step_sha256".into(),
            design_field: Some("design".into()),
            version_field: Some("version".into()),
        }
    }

    fn sidecar_file(dir: &Path, text: &str) -> PathBuf {
        let file = dir.join("Desk.step");
        std::fs::write(dir.join("Desk.step.fusion.json"), text).unwrap();
        file
    }

    #[test]
    fn a_matching_sidecar_gives_the_design_and_version_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = sidecar_file(dir.path(), r#"{"format":"pdm-sidecar/1","step_sha256":"ABC123","design":"D-7","version":12}"#);
        assert_eq!(spec().read(&file, "abc123"), SidecarRead::Matches { design: Some("D-7".into()), version: Some("12".into()) });
        let file = sidecar_file(dir.path(), r#"{"format":"pdm-sidecar/1","step_sha256":"abc123","design":5,"version":"v2"}"#);
        assert_eq!(spec().read(&file, "abc123"), SidecarRead::Matches { design: Some("5".into()), version: Some("v2".into()) });
        let file = sidecar_file(dir.path(), r#"{"format":"pdm-sidecar/1","step_sha256":"abc123","design":""}"#);
        assert_eq!(spec().read(&file, "abc123"), SidecarRead::Matches { design: None, version: None });
    }

    #[test]
    fn another_hash_is_stale_and_no_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = sidecar_file(dir.path(), r#"{"format":"pdm-sidecar/1","step_sha256":"old"}"#);
        assert_eq!(spec().read(&file, "new"), SidecarRead::Stale);
        std::fs::remove_file(dir.path().join("Desk.step.fusion.json")).unwrap();
        assert_eq!(spec().read(&file, "new"), SidecarRead::Missing);
    }

    #[test]
    fn a_sidecar_that_does_not_read_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let file = sidecar_file(dir.path(), "not json at all");
        assert!(matches!(spec().read(&file, "x"), SidecarRead::Unreadable(why) if why.starts_with("it is not JSON")));
        let file = sidecar_file(dir.path(), r#"{"format":"other/9","step_sha256":"x"}"#);
        assert_eq!(spec().read(&file, "x"), SidecarRead::Unreadable(r#"its format is "other/9", not pdm-sidecar/1"#.into()));
        let file = sidecar_file(dir.path(), r#"{"step_sha256":"x"}"#);
        assert_eq!(spec().read(&file, "x"), SidecarRead::Unreadable("its format is missing, not pdm-sidecar/1".into()));
        let file = sidecar_file(dir.path(), r#"{"format":"pdm-sidecar/1"}"#);
        assert_eq!(spec().read(&file, "x"), SidecarRead::Unreadable("it has no text field step_sha256".into()));
        let file = sidecar_file(dir.path(), "[1, 2]");
        assert_eq!(spec().read(&file, "x"), SidecarRead::Unreadable("it is not a JSON object".into()));
    }

    #[test]
    fn a_sidecar_field_becomes_an_item_property() {
        assert_eq!(property_key("design_id"), "export.design_id");
        assert_eq!(property_value("12"), serde_json::json!(12));
        assert_eq!(property_value("v2"), serde_json::json!("v2"));
        assert_eq!(property_text(&serde_json::json!("D-7")), Some("D-7".into()));
        assert_eq!(property_text(&serde_json::json!(5)), Some("5".into()));
        assert_eq!(property_text(&serde_json::json!("")), None);
        assert_eq!(property_text(&serde_json::json!(null)), None);
    }

    #[test]
    fn the_sidecar_is_named_beside_the_export() {
        let s = spec();
        let file = Path::new("C:/PDM/Desk/Desk.step");
        assert_eq!(s.path_for(file), PathBuf::from("C:/PDM/Desk/Desk.step.fusion.json"));
        assert_eq!(s.file_name_for(file), "Desk.step.fusion.json");
        assert!(s.handles(Path::new("C:/PDM/Desk.STEP")));
        assert!(!s.handles(Path::new("C:/PDM/Desk.fusion.json")));
    }

    #[test]
    fn a_connector_without_sidecar_settings_reads_as_unreadable() {
        let c = AgentConfig::from_toml("[[connector]]\nid = \"e\"\nkind = \"export\"\nextensions = [\"step\"]\n");
        // The configuration refuses an export connector without a sidecar. The connector built
        // from such a configuration still reads as unreadable.
        assert!(c.is_err());
        let mut raw = AgentConfig::default_config().connectors.remove(0);
        raw.kind = crate::config::ConnectorKind::Export;
        raw.extensions = vec!["step".into()];
        let e = ExportConnector::from_config(&raw);
        assert!(e.sidecar().unwrap().sha256_field.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let file = sidecar_file(dir.path(), "{}");
        assert_eq!(e.sidecar().unwrap().read(&file, "x"), SidecarRead::Unreadable("the connector has no sidecar settings".into()));
    }

    #[test]
    fn an_export_connector_opens_like_files_and_reports_its_settings() {
        let c = AgentConfig::from_toml(
            "[[connector]]\nid = \"cad\"\nkind = \"export\"\nextensions = [\"step\"]\nauto_checkin = true\n[connector.sidecar]\nsuffix = \".s.json\"\nsha256_field = \"h\"\n",
        )
        .unwrap();
        let mut e = ExportConnector::from_config(&c.connectors[0]);
        assert_eq!(e.info().kind, "export");
        assert_eq!(e.info().extensions, vec!["step"]);
        assert_eq!(e.operations(), [Operation::Open].into_iter().collect());
        assert_eq!(e.status(), ConnectorStatus::Ready);
        assert!(e.auto_checkin());
        assert_eq!(e.sidecar().unwrap().suffix, ".s.json");
        assert!(matches!(e.open(Path::new("x.step"), true), Err(crate::connector::ConnectorError::Unsupported(Operation::OpenReadOnly, _))));
    }

    #[test]
    fn pending_exports_are_due_once_quiet_and_a_retry_keeps_its_first_time() {
        let t0 = Instant::now();
        let mut p = PendingExports::default();
        assert!(p.is_empty());
        p.saved(PathBuf::from("a.step"), "1".into(), t0);
        assert!(p.due(t0 + Duration::from_secs(1), EXPORT_QUIET).is_empty());
        let due = p.due(t0 + Duration::from_secs(2), EXPORT_QUIET);
        assert_eq!(due, vec![DueExport { path: PathBuf::from("a.step"), sha256: "1".into(), first: t0 }]);
        assert!(p.is_empty());
        p.wait_again(due.into_iter().next().unwrap(), t0 + Duration::from_secs(3));
        assert!(!p.is_empty());
        let again = p.due(t0 + Duration::from_secs(5), EXPORT_QUIET);
        assert_eq!(again, vec![DueExport { path: PathBuf::from("a.step"), sha256: "1".into(), first: t0 }]);
    }

    #[test]
    fn a_later_save_with_a_new_hash_wins_over_a_retry() {
        let t0 = Instant::now();
        let mut p = PendingExports::default();
        p.saved(PathBuf::from("a.step"), "old".into(), t0);
        let due = p.due(t0 + Duration::from_secs(2), EXPORT_QUIET).remove(0);
        p.saved(PathBuf::from("a.step"), "new".into(), t0 + Duration::from_secs(2));
        p.wait_again(due, t0 + Duration::from_secs(2));
        let later = p.due(t0 + Duration::from_secs(4), EXPORT_QUIET);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].sha256, "new");
        p.removed(Path::new("gone.step"));
    }
}
