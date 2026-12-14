//! What the agent asks of a program, whatever the program is.
//!
//! A [`Connector`] stands for one program (SolidCraft, CamCraft, Fusion, or "any file opened
//! with its default program"). It says which file types it handles and which [`Operation`]s it
//! can do right now. The agent checks the set before it relies on one, so a connector that
//! can't do something (its program's channel is off, or the program has no way to do it) only
//! narrows what the agent offers, and never breaks a check-in or check-out.

use crate::lock::LockConvention;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Something the agent may ask a program to do. The names are also the configuration keys for
/// an MCP connector's tool mapping, and the tool names a PDM plugin serves (`pdm_connector_<name>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// List the documents the program has open, with unsaved flags where it knows them.
    OpenDocuments,
    /// Open a file in the program.
    Open,
    /// Open a file so the program refuses to save over it.
    OpenReadOnly,
    /// Save the active document.
    Save,
    /// Write a document in another format (STEP, DXF, PDF, ...).
    Export,
    /// A picture of a document.
    Thumbnail,
    /// Read the PDM's item id stored in a document.
    ReadItemId,
    /// Store the PDM's item id in a document.
    WriteItemId,
    /// The program tells the agent itself when a document is opened, saved or closed.
    Events,
    /// CAM: build a job for a part from a template.
    CamBuildJob,
    /// CAM: read a job's state (open file, model version, operations up to date).
    CamJobStatus,
    /// CAM: post a job to NC code.
    CamPost,
    /// CAM: the files a job reads besides itself when it is posted (its posts, whether it carries
    /// a machine), read from the saved job with no CAM program running.
    CamJobFiles,
    /// CAM: read a nested sheet's contours (with the depths its layers carry) and the template's
    /// tools, so a client can plan a sheet job. Changes nothing.
    CamSheetFeatures,
    /// CAM: build a sheet job (holes, pockets, cut-outs) from a checked plan, from a template.
    CamBuildSheetJob,
    /// CAM: import a job's pinned model again when the job holds another version of it, and save the job.
    CamRefreshModel,
}

impl Operation {
    pub const ALL: [Operation; 16] = [
        Operation::OpenDocuments,
        Operation::Open,
        Operation::OpenReadOnly,
        Operation::Save,
        Operation::Export,
        Operation::Thumbnail,
        Operation::ReadItemId,
        Operation::WriteItemId,
        Operation::Events,
        Operation::CamBuildJob,
        Operation::CamJobStatus,
        Operation::CamPost,
        Operation::CamJobFiles,
        Operation::CamSheetFeatures,
        Operation::CamBuildSheetJob,
        Operation::CamRefreshModel,
    ];

    /// The configuration and tool-name form, `open_read_only`.
    pub fn name(self) -> &'static str {
        match self {
            Operation::OpenDocuments => "open_documents",
            Operation::Open => "open",
            Operation::OpenReadOnly => "open_read_only",
            Operation::Save => "save",
            Operation::Export => "export",
            Operation::Thumbnail => "thumbnail",
            Operation::ReadItemId => "read_item_id",
            Operation::WriteItemId => "write_item_id",
            Operation::Events => "events",
            Operation::CamBuildJob => "cam_build_job",
            Operation::CamJobStatus => "cam_job_status",
            Operation::CamPost => "cam_post",
            Operation::CamJobFiles => "cam_job_files",
            Operation::CamSheetFeatures => "cam_sheet_features",
            Operation::CamBuildSheetJob => "cam_build_sheet_job",
            Operation::CamRefreshModel => "cam_refresh_model",
        }
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a connector is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorInfo {
    /// The configuration's id for it (`solidcraft`, `fusion`, `drawings`).
    pub id: String,
    /// The connector kind (`solidcraft`, `camcraft`, `files`, `export`, `mcp`).
    pub kind: String,
    /// File extensions it handles, lower case, no dot.
    pub extensions: Vec<String>,
}

/// Whether a connector can work now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectorStatus {
    /// Everything it offers works.
    Ready,
    /// It works with fewer operations, and says why (a program's channel is off).
    Limited(String),
    /// Nothing works now, and why (the program isn't running, or the connector isn't built yet).
    Off(String),
}

/// A document a program has open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDocument {
    /// What the program calls it (often the file name without extension).
    pub name: String,
    /// Its file, when the program says.
    pub path: Option<PathBuf>,
    /// Unsaved changes, when the program says.
    pub dirty: Option<bool>,
    /// Opened read-only, when the program says.
    pub read_only: Option<bool>,
    /// The one in front.
    pub active: bool,
}

/// Why an operation didn't happen.
#[derive(Debug)]
pub enum ConnectorError {
    /// This connector can't do that, or can't now. The agent treats it as a missing feature.
    Unsupported(Operation, String),
    /// The program isn't reachable now.
    Off(String),
    /// The program was asked and refused or failed; its words.
    Failed(String),
    /// A CAM build stopped at one of its steps: the step's name and the program's words. A caller
    /// can tell a refused model ([`IMPORT_MODEL_STEP`]) from other failures.
    StepFailed { step: String, error: String },
}

/// The step a CAM connector names in [`ConnectorError::StepFailed`] when its program refused the
/// model file of a build.
pub const IMPORT_MODEL_STEP: &str = "import model";

/// The step a CAM connector names in [`ConnectorError::StepFailed`] when the imported model is not where
/// the design puts it ([`crate::place`]). It never starts the STEP fallback.
pub const CHECK_PLACE_STEP: &str = "check model place";

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectorError::Unsupported(op, why) => write!(f, "{op} isn't available: {why}"),
            ConnectorError::Off(why) => write!(f, "not reachable: {why}"),
            ConnectorError::Failed(why) => write!(f, "{why}"),
            ConnectorError::StepFailed { step, error } => write!(f, "the build stopped at {step}: {error}"),
        }
    }
}

impl std::error::Error for ConnectorError {}

pub type Result<T> = std::result::Result<T, ConnectorError>;

/// One program the agent works with. Every operation has a default that answers
/// [`ConnectorError::Unsupported`]; a connector overrides what it can do and lists it in
/// [`Connector::operations`].
pub trait Connector: Send {
    fn info(&self) -> &ConnectorInfo;

    /// The operations that work right now. May change as the program starts, stops or turns a
    /// channel on or off; ask again before relying on one.
    fn operations(&mut self) -> BTreeSet<Operation>;

    fn status(&mut self) -> ConnectorStatus;

    /// The program's lock-file convention, if it has one, for the folder watcher.
    fn lock_convention(&self) -> Option<Arc<dyn LockConvention>> {
        None
    }

    /// Reading and writing the PDM's stamp in the program's design files, if it can
    /// ([`crate::stamp`]).
    fn design_stamp(&self) -> Option<Arc<dyn crate::stamp::DesignStamp>> {
        None
    }

    /// For a connector whose program writes a sidecar file beside each export ([`crate::export`]): how to read it.
    /// The saved check, the design check and the check-in note use it.
    fn sidecar(&self) -> Option<crate::export::SidecarSpec> {
        None
    }

    /// Whether the always-running agent checks in this connector's files on its own after a complete save
    /// (the configuration's `auto_checkin`).
    fn auto_checkin(&self) -> bool {
        false
    }

    /// Reading and writing the design properties in the program's design files, if it can
    /// ([`crate::props`]).
    fn design_properties(&self) -> Option<Arc<dyn crate::props::DesignProperties>> {
        None
    }

    /// Measuring the bodies of the program's design files, if it can ([`crate::place`]).
    fn body_boxes(&self) -> Option<Arc<dyn crate::place::BodyBoxes>> {
        None
    }

    /// Reading the links of the program's design files, if it can ([`crate::links`]).
    fn design_links(&self) -> Option<Arc<dyn crate::links::DesignLinks>> {
        None
    }

    fn open_documents(&mut self) -> Result<Vec<OpenDocument>> {
        Err(unsupported(Operation::OpenDocuments))
    }

    /// The process of the program window this connector reaches (SolidCraft: the window with the
    /// control channel). `None` when it cannot tell.
    fn reachable_pid(&mut self) -> Option<u32> {
        None
    }

    /// The process ids of the program's other windows on this computer, which this connector cannot
    /// reach. `None` when it cannot tell.
    fn other_windows(&mut self) -> Option<Vec<u32>> {
        None
    }

    /// For a connector that follows its program: whether its open documents may have changed since
    /// the last call (the first call answers `Some(true)`). `None` when it cannot follow, so the
    /// caller reads the documents again on a timer.
    fn documents_changed(&mut self) -> Option<bool> {
        None
    }

    /// Close any connection to the program. The next call opens one again.
    fn disconnect(&mut self) {}

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        let _ = path;
        Err(unsupported(if read_only { Operation::OpenReadOnly } else { Operation::Open }))
    }

    fn export(&mut self, source: &Path, target: &Path, format: &str) -> Result<()> {
        let _ = (source, target, format);
        Err(unsupported(Operation::Export))
    }

    fn read_item_id(&mut self, path: &Path) -> Result<Option<Value>> {
        let _ = path;
        Err(unsupported(Operation::ReadItemId))
    }

    fn write_item_id(&mut self, path: &Path, item: &Value) -> Result<()> {
        let _ = (path, item);
        Err(unsupported(Operation::WriteItemId))
    }

    /// Run any operation with JSON arguments and get its JSON result. This is for operations with
    /// no method of their own yet (save, thumbnail, the CAM steps) and for development. A
    /// connector that reaches its program through tools (MCP) offers every available operation here.
    fn call(&mut self, op: Operation, args: &Value) -> Result<Value> {
        let _ = args;
        Err(unsupported(op))
    }
}

/// The plain "not offered by this connector" error.
pub fn unsupported(op: Operation) -> ConnectorError {
    ConnectorError::Unsupported(op, "this connector doesn't offer it".into())
}

/// Lower-case extension of `path`, without the dot.
pub fn extension_of(path: &Path) -> Option<String> {
    path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn names_match_serde() {
        for op in Operation::ALL {
            assert_eq!(serde_json::to_value(op).unwrap(), Value::String(op.name().into()));
            let back: Operation = serde_json::from_value(Value::String(op.name().into())).unwrap();
            assert_eq!(back, op);
        }
    }

    struct Bare(ConnectorInfo);
    impl Connector for Bare {
        fn info(&self) -> &ConnectorInfo {
            &self.0
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            BTreeSet::new()
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
    }

    #[test]
    fn defaults_are_unsupported_by_name() {
        let mut c = Bare(ConnectorInfo { id: "x".into(), kind: "files".into(), extensions: vec![] });
        let e = c.open(Path::new("a.sc"), true).unwrap_err();
        assert!(matches!(e, ConnectorError::Unsupported(Operation::OpenReadOnly, _)), "{e}");
        assert!(c.lock_convention().is_none());
        assert_eq!(extension_of(Path::new("C:/w/A.SC")), Some("sc".into()));
    }

    #[test]
    fn a_failed_step_names_the_step_and_its_words() {
        let e = ConnectorError::StepFailed { step: "import model".into(), error: "x".into() };
        assert_eq!(e.to_string(), "the build stopped at import model: x");
    }
}
