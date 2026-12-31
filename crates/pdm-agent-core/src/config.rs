//! The agent's configuration: which connectors, for which file types.
//!
//! One TOML file per user. Each `[[connector]]` names a program the agent works with:
//!
//! ```toml
//! [[connector]]
//! id = "solidcraft"
//! kind = "solidcraft"          # built in: control channel, lock files, CLI
//!
//! [[connector]]
//! id = "drawings"
//! kind = "files"               # any file type, opened with its default program
//! extensions = ["pdf", "dxf"]
//!
//! [[connector]]
//! id = "cad-export"
//! kind = "export"              # exports with a sidecar file, like STEP from a CAD add-in
//! extensions = ["step", "stp"]
//! [connector.sidecar]
//! suffix = ".fusion.json"
//! sha256_field = "step_sha256"
//!
//! [[connector]]
//! id = "fusion"
//! kind = "mcp"                 # a program's own MCP server, on this computer only
//! url = "http://127.0.0.1:27182/mcp"
//! extensions = ["f3d"]
//! [connector.operations.open_documents]
//! tool = "<a tool from the server's tools/list>"
//! ```
//!
//! A **plugin** is any MCP server, in any language, that serves the PDM operations as tools named
//! `pdm_connector_<operation>` (`pdm_connector_open`, `pdm_connector_open_documents`, ...). It is configured as `kind = "mcp"`
//! with `profile = "plugin"` and needs no tool mapping. So there is one way to add a program: an MCP
//! server, either the program's own (mapped here) or one written for the PDM.

use crate::connector::Operation;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// The signed-in user's own folder: `%USERPROFILE%` on Windows, `$HOME` elsewhere.
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The rest of a path that starts with `~` (`~`, `~/...`, `~\...`), else `None`.
fn tilde_rest(text: &str) -> Option<&str> {
    if text == "~" {
        return Some("");
    }
    text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"))
}

fn join_home(home: &Path, rest: &str) -> PathBuf {
    rest.split(['/', '\\']).filter(|s| !s.is_empty()).fold(home.to_path_buf(), |p, part| p.join(part))
}

fn expand_value(v: &mut Value, home: Option<&Path>, what: &str, problems: &mut Vec<String>) {
    match v {
        Value::String(text) => {
            if let Some(rest) = tilde_rest(text) {
                match home {
                    Some(h) => *text = join_home(h, rest).display().to_string(),
                    None => problems.push(format!("{what}: `{text}` starts with ~, but the user's folder isn't known (no USERPROFILE)")),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| expand_value(i, home, what, problems)),
        Value::Object(map) => map.values_mut().for_each(|i| expand_value(i, home, what, problems)),
        _ => {}
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// The folder local copies go under. Use the same path on every PC.
    #[serde(default)]
    pub local_root: Option<PathBuf>,
    /// The project folder CAM jobs go in, one folder per piece (`<cam_jobs_dir>/<piece>/`).
    /// No default, so pushing to CAM needs it set.
    #[serde(default)]
    pub cam_jobs_dir: Option<String>,
    /// The project folder the shop files are kept in, as PDM items: CAM templates, machines,
    /// posts, tool libraries. CAM jobs are built and posted only from checked-in, current versions
    /// there. No default.
    #[serde(default)]
    pub shop_dir: Option<String>,
    /// The metadata key (reverse-DNS) under which the agent stamps each design it adds with an id,
    /// so a check-in can refuse another design copied over the file. No default: without it
    /// nothing is stamped or checked.
    #[serde(default)]
    pub design_stamp_key: Option<String>,
    /// On a shop-floor PC: the folder released CAM programs are pulled into (`cam-pull`,
    /// `pdm_cam_pull`), a full path; it needn't be in the local root. No default.
    #[serde(default)]
    pub floor_dir: Option<PathBuf>,
    /// The folder that the Post program menu item writes programs into, a full path. Default: the
    /// CAM job's own folder.
    #[serde(default)]
    pub post_dir: Option<PathBuf>,
    /// The file type of a posted program, such as `sbp`, for the Post program menu item. No
    /// default: the item refuses without it.
    #[serde(default)]
    pub program_extension: Option<String>,
    #[serde(default, rename = "connector")]
    pub connectors: Vec<ConnectorConfig>,
    /// The PDM server (milestone M6). Without it, the PDM commands need `--dev-server DIR`.
    #[serde(default)]
    pub server: Option<ServerConfig>,
    /// CAM jobs queued on the server (`[cam]`).
    #[serde(default)]
    pub cam: Option<CamQueueConfig>,
    /// This PC claims and runs CAM jobs from the server (`[runner]`).
    #[serde(default)]
    pub runner: Option<RunnerConfig>,
    /// The always-running agent watches the server for check-outs made or undone elsewhere (the
    /// web portal, another PC) and tells the user. Default on. Off: the agent renews and ends its
    /// own check-outs as before, and tells no one about the others.
    #[serde(default = "lease_watch_by_default")]
    pub lease_watch: bool,
    /// Copy the design properties that the design program allows (SolidCraft: project, revision,
    /// author, organization, description, material, finish, license) between each design and its
    /// item on the server, and send a new design's part number when it is added. Default on. Off:
    /// the agent does not read or write them.
    #[serde(default = "design_properties_by_default")]
    pub design_properties: bool,
    /// Send the files each design links as the version's references at add and check-in (default true).
    #[serde(default = "design_references_by_default")]
    pub design_references: bool,
    /// The always-running agent watches the user settings file of the FoundryPDM panel plugin for
    /// SolidCraft (`solidcraft-plugin/`) and runs each button press. Default on: the plugin install is
    /// the opt-in, and without the plugin the watch only finds no file. Off: the agent does not read the file.
    #[serde(default = "solidcraft_panel_by_default")]
    pub solidcraft_panel: bool,
    /// The names that `pdm-agent import` skips, files and folders. `*` and `?` are wildcards, and
    /// case is not counted.
    #[serde(default = "import_skip_by_default")]
    pub import_skip: Vec<String>,
}

/// The job kinds a CAM runner may claim.
pub const CAM_JOB_KINDS: [&str; 2] = ["cam.build", "cam.sheet"];

/// The `[cam]` section: how queued CAM jobs are sent.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CamQueueConfig {
    /// The pool `cam-queue` uses when no `--pool` is given.
    #[serde(default)]
    pub runner_pool: Option<String>,
}

/// The `[runner]` section: this PC claims and runs CAM jobs. It needs `cam_jobs_dir`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// The pool this PC claims from.
    pub pool: String,
    /// The job kinds it claims. Default: both CAM kinds.
    #[serde(default = "default_runner_kinds")]
    pub kinds: Vec<String>,
    /// Seconds between asks for a job, 5 to 3600. Default 15.
    #[serde(default = "default_every_seconds")]
    pub every_seconds: u64,
    /// Seconds a claimed job is held without a report, 60 to 3600. Default 1800.
    #[serde(default = "default_lease_seconds")]
    pub lease_seconds: u32,
}

fn default_runner_kinds() -> Vec<String> {
    CAM_JOB_KINDS.iter().map(|k| k.to_string()).collect()
}

fn default_every_seconds() -> u64 {
    15
}

fn default_lease_seconds() -> u32 {
    1800
}

/// A pool name the server takes: 1 to 64 characters of a to z, 0 to 9, `.`, `-` and `_`, starting
/// with a letter or digit.
pub fn valid_pool(pool: &str) -> Result<(), String> {
    if pool.is_empty() || pool.len() > 64 {
        return Err(format!("`{pool}` must have 1 to 64 characters"));
    }
    let chars_ok = pool.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'));
    let starts_ok = pool.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if chars_ok && starts_ok {
        Ok(())
    } else {
        Err(format!("`{pool}` may hold only a to z, 0 to 9, `.`, `-` and `_`, and must start with a letter or digit"))
    }
}

fn lease_watch_by_default() -> bool {
    true
}

fn design_properties_by_default() -> bool {
    true
}

fn design_references_by_default() -> bool {
    true
}

fn solidcraft_panel_by_default() -> bool {
    true
}

fn import_skip_by_default() -> Vec<String> {
    ["*.bak", "~$*", ".*", "Thumbs.db", "desktop.ini"].iter().map(|p| p.to_string()).collect()
}

impl Default for AgentConfig {
    /// The same as an empty configuration file: the lease watch is on.
    fn default() -> Self {
        AgentConfig {
            local_root: None,
            cam_jobs_dir: None,
            shop_dir: None,
            design_stamp_key: None,
            floor_dir: None,
            post_dir: None,
            program_extension: None,
            connectors: Vec::new(),
            server: None,
            cam: None,
            runner: None,
            lease_watch: true,
            design_properties: true,
            design_references: true,
            solidcraft_panel: true,
            import_skip: import_skip_by_default(),
        }
    }
}

/// Where the PDM server is. The sign-in token is never in this file: `pdm-agent sign-in` puts it
/// in the Windows Credential Manager (milestone M5).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// `https://...`, or `http://` on this computer only (a scratch server).
    pub url: String,
    /// Seconds a request may wait for the server to read or answer. Default 60.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// The kinds of connector the agent has.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorKind {
    /// Built in: SolidCraft's control channel, its lock files, `solidcraft-cli`.
    Solidcraft,
    /// Built in: CamCraft job scripts, `camcraft-cli`, the window's `--mcp-port`.
    Camcraft,
    /// Any file type, opened with its default program (or a named one). Nothing else.
    Files,
    /// Files a program or an add-in exports, each with a sidecar file beside it that names its SHA-256. Opened like `files`.
    Export,
    /// A program's MCP server on this computer, or a PDM plugin written as an MCP server.
    Mcp,
}

impl ConnectorKind {
    pub fn name(self) -> &'static str {
        match self {
            ConnectorKind::Solidcraft => "solidcraft",
            ConnectorKind::Camcraft => "camcraft",
            ConnectorKind::Files => "files",
            ConnectorKind::Export => "export",
            ConnectorKind::Mcp => "mcp",
        }
    }

    /// The extensions a connector of this kind handles when the configuration names none.
    pub fn default_extensions(self) -> &'static [&'static str] {
        match self {
            ConnectorKind::Solidcraft => &["sc", "solidcraft"],
            ConnectorKind::Camcraft => &["camproj"],
            ConnectorKind::Files | ConnectorKind::Export | ConnectorKind::Mcp => &[],
        }
    }
}

/// How an MCP connector's operations reach the server's tools.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpProfile {
    /// The server is a program's own (Fusion's, CamCraft's); `operations` maps each PDM
    /// operation to one of its tools.
    #[default]
    Mapped,
    /// The server is a PDM plugin: it serves `pdm_connector_<operation>` tools itself.
    Plugin,
}

/// What the SolidCraft connector does when `solidcraft-cli` rebuilt a design with another shape than the
/// bodies saved in it (SolidCraft 0.77.0 and later say so). The split, the flat STEP copy and the size check
/// read it. A design write never saves such a design, whatever this says.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RebuiltBodies {
    /// Go on with the rebuilt bodies, and say which bodies changed. A new SolidCraft release must not
    /// stop all work, and the note names each changed body.
    #[default]
    Warn,
    /// Stop before a part, a CAM job or a STEP copy is made from a design with a changed body.
    Refuse,
}

/// One `[[connector]]`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConnectorConfig {
    pub id: String,
    pub kind: ConnectorKind,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// File extensions, lower case, no dot. Empty: the kind's defaults.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// The program to start (SolidCraft, CamCraft), or for `files` a program to open with
    /// instead of the default one.
    #[serde(default)]
    pub program: Option<PathBuf>,
    /// The program's command-line tool (`solidcraft-cli`, `camcraft-cli`).
    #[serde(default)]
    pub cli: Option<PathBuf>,
    /// `solidcraft`: the control folder, when not the default.
    #[serde(default)]
    pub control_dir: Option<PathBuf>,
    /// `solidcraft`: [`RebuiltBodies`]. Default `warn`.
    #[serde(default)]
    pub rebuilt_bodies: RebuiltBodies,
    /// `mcp`: a Streamable HTTP endpoint on this computer (127.0.0.1, localhost or [::1]).
    #[serde(default)]
    pub url: Option<String>,
    /// `mcp`: a program that serves MCP on stdio, then its arguments.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub profile: Option<McpProfile>,
    /// `mcp` with the `mapped` profile: which tool does each operation.
    #[serde(default)]
    pub operations: BTreeMap<Operation, ToolMapping>,
    /// Settings only one kind reads (`[connector.settings]`), such as a CamCraft template. The
    /// connector checks them itself.
    #[serde(default)]
    pub settings: Value,
    /// `export`: the sidecar file beside each export.
    #[serde(default)]
    pub sidecar: Option<SidecarConfig>,
    /// `export`: the always-running agent checks in a complete save on its own. Default off.
    #[serde(default)]
    pub auto_checkin: bool,
}

/// `[connector.sidecar]` of an `export` connector: the sidecar file a program writes beside each export.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SidecarConfig {
    /// Added to the export's file name: with `.fusion.json`, the sidecar of `A.step` is `A.step.fusion.json`.
    pub suffix: String,
    /// When set, the sidecar's `format` field must be this text.
    #[serde(default)]
    pub format: Option<String>,
    /// The sidecar field that holds the export's SHA-256 (hex).
    pub sha256_field: String,
    /// The sidecar field that names the design, for the design check at check-in. Each new version
    /// keeps it as the item property `export.<field>`.
    #[serde(default)]
    pub design_field: Option<String>,
    /// The sidecar field that names the program's own version of the design, for the check-in note.
    /// Each new version keeps it as the item property `export.<field>`.
    #[serde(default)]
    pub version_field: Option<String>,
}

fn enabled_by_default() -> bool {
    true
}

/// One operation's tool on an MCP server.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolMapping {
    /// The tool's name, as the server's `tools/list` gives it.
    pub tool: String,
    /// The tool's arguments. A string that is exactly `{name}` becomes that value (typed); `{name}`
    /// inside a longer string is replaced by its text. Names: `path`, `target`, `format`,
    /// `read_only`, `item`.
    #[serde(default)]
    pub arguments: Value,
    /// A JSON pointer (`/document/path`) into the tool's structured result, when the value the
    /// operation needs is inside it.
    #[serde(default)]
    pub result: Option<String>,
}

impl ConnectorConfig {
    /// The extensions this connector handles, with the kind's defaults when none are named.
    pub fn effective_extensions(&self) -> Vec<String> {
        if self.extensions.is_empty() {
            self.kind.default_extensions().iter().map(|e| e.to_string()).collect()
        } else {
            self.extensions.clone()
        }
    }

    pub fn profile(&self) -> McpProfile {
        self.profile.unwrap_or_default()
    }
}

/// Everything wrong with a configuration, each problem in its own words.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub problems: Vec<String>,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the agent's configuration has {} problem(s):", self.problems.len())?;
        for p in &self.problems {
            write!(f, "\n- {p}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

impl AgentConfig {
    /// With no configuration file: SolidCraft only.
    pub fn default_config() -> AgentConfig {
        AgentConfig {
            local_root: None,
            cam_jobs_dir: None,
            shop_dir: None,
            design_stamp_key: None,
            floor_dir: None,
            post_dir: None,
            program_extension: None,
            server: None,
            cam: None,
            runner: None,
            lease_watch: true,
            design_properties: true,
            design_references: true,
            solidcraft_panel: true,
            import_skip: import_skip_by_default(),
            connectors: vec![ConnectorConfig {
                id: "solidcraft".into(),
                kind: ConnectorKind::Solidcraft,
                enabled: true,
                extensions: vec![],
                program: None,
                cli: None,
                control_dir: None,
                rebuilt_bodies: RebuiltBodies::Warn,
                url: None,
                command: vec![],
                profile: None,
                operations: BTreeMap::new(),
                settings: Value::Null,
                sidecar: None,
                auto_checkin: false,
            }],
        }
    }

    /// Read and check a configuration. A path that starts with `~` is in the signed-in user's own
    /// folder (`%USERPROFILE%`), so one file serves every PC and user: `local_root = "~/PDM"`.
    pub fn from_toml(text: &str) -> Result<AgentConfig, ConfigError> {
        AgentConfig::from_toml_with_home(text, user_home().as_deref())
    }

    /// [`AgentConfig::from_toml`] with the user's folder given (tests).
    pub fn from_toml_with_home(text: &str, home: Option<&Path>) -> Result<AgentConfig, ConfigError> {
        let mut config: AgentConfig = toml::from_str(text).map_err(|e| ConfigError { problems: vec![e.to_string()] })?;
        let problems = config.expand_home(home);
        if !problems.is_empty() {
            return Err(ConfigError { problems });
        }
        config.validate()?;
        Ok(config)
    }

    /// Replace a leading `~` in every path setting (and in connector settings' text values) with
    /// the user's folder. Names each path it can't expand.
    fn expand_home(&mut self, home: Option<&Path>) -> Vec<String> {
        let mut problems = Vec::new();
        let path = |p: &mut Option<PathBuf>, what: &str, problems: &mut Vec<String>| {
            if let Some(v) = p.as_mut()
                && let Some(text) = v.to_str()
                && let Some(rest) = tilde_rest(text)
            {
                match home {
                    Some(h) => *v = join_home(h, rest),
                    None => problems.push(format!("{what} `{text}` starts with ~, but the user's folder isn't known (no USERPROFILE)")),
                }
            }
        };
        path(&mut self.local_root, "local_root", &mut problems);
        path(&mut self.floor_dir, "floor_dir", &mut problems);
        for c in &mut self.connectors {
            let id = c.id.clone();
            path(&mut c.program, &format!("connector `{id}` program"), &mut problems);
            path(&mut c.cli, &format!("connector `{id}` cli"), &mut problems);
            path(&mut c.control_dir, &format!("connector `{id}` control_dir"), &mut problems);
            expand_value(&mut c.settings, home, &format!("connector `{id}` settings"), &mut problems);
        }
        problems
    }

    pub fn load(path: &Path) -> Result<AgentConfig, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError { problems: vec![format!("{}: {e}", path.display())] })?;
        AgentConfig::from_toml(&text)
    }

    /// The enabled connectors.
    pub fn enabled(&self) -> impl Iterator<Item = &ConnectorConfig> {
        self.connectors.iter().filter(|c| c.enabled)
    }

    /// Check the whole configuration and list every problem.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        if let Some(dir) = &self.cam_jobs_dir
            && let Err(e) = crate::paths::ProjectPath::new(dir)
        {
            problems.push(format!("cam_jobs_dir: {e}"));
        }
        if let Some(dir) = &self.shop_dir
            && let Err(e) = crate::paths::ProjectPath::new(dir)
        {
            problems.push(format!("shop_dir: {e}"));
        }
        if let Some(key) = &self.design_stamp_key
            && let Err(e) = crate::stamp::valid_key(key)
        {
            problems.push(format!("design_stamp_key: {e}"));
        }
        if let (Some(shop), Some(jobs)) = (&self.shop_dir, &self.cam_jobs_dir)
            && let (Ok(shop), Ok(jobs)) = (crate::paths::ProjectPath::new(shop), crate::paths::ProjectPath::new(jobs))
            && (shop.key() == jobs.key() || shop.key().starts_with(&format!("{}/", jobs.key())) || jobs.key().starts_with(&format!("{}/", shop.key())))
        {
            problems.push("shop_dir and cam_jobs_dir must be separate folders: jobs change all the time, shop files only by check-in".into());
        }
        if let Some(dir) = &self.floor_dir
            && !dir.is_absolute()
        {
            problems.push(format!("floor_dir `{}` must be a full path", dir.display()));
        }
        if let Some(root) = &self.local_root
            && !root.is_absolute()
        {
            problems.push(format!("local_root `{}` must be a full path", root.display()));
        }
        if let Some(server) = &self.server
            && !(server.url.starts_with("https://") || is_loopback_url(&server.url))
        {
            problems.push(format!("server.url `{}` must start with https://, or be http:// on this computer", server.url));
        }
        if let Some(pool) = self.cam.as_ref().and_then(|c| c.runner_pool.as_ref())
            && let Err(e) = valid_pool(pool)
        {
            problems.push(format!("[cam] runner_pool: {e}"));
        }
        if let Some(runner) = &self.runner {
            if let Err(e) = valid_pool(&runner.pool) {
                problems.push(format!("[runner] pool: {e}"));
            }
            if runner.kinds.is_empty() {
                problems.push("[runner] kinds needs at least one kind: cam.build or cam.sheet".into());
            }
            for kind in &runner.kinds {
                if !CAM_JOB_KINDS.contains(&kind.as_str()) {
                    problems.push(format!("[runner] kinds: `{kind}` is not a kind this runner does; use cam.build or cam.sheet"));
                }
            }
            if !(5..=3600).contains(&runner.every_seconds) {
                problems.push(format!("[runner] every_seconds {} must be from 5 to 3600", runner.every_seconds));
            }
            if !(60..=3600).contains(&runner.lease_seconds) {
                problems.push(format!("[runner] lease_seconds {} must be from 60 to 3600", runner.lease_seconds));
            }
            if self.cam_jobs_dir.is_none() {
                problems.push("[runner] needs cam_jobs_dir: this PC builds the CAM jobs in that folder".into());
            }
        }
        let mut ids = BTreeSet::new();
        let mut owners: BTreeMap<String, String> = BTreeMap::new();
        for c in &self.connectors {
            let who = format!("connector `{}`", c.id);
            if c.id.is_empty() || !c.id.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_') {
                problems.push(format!("{who}: an id is lower-case letters, digits, `-` and `_`"));
            }
            if !ids.insert(c.id.as_str()) {
                problems.push(format!("{who}: the id is used twice"));
            }
            for ext in &c.extensions {
                if ext.is_empty() || ext.starts_with('.') || !ext.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()) {
                    problems.push(format!("{who}: extension `{ext}` must be lower case with no dot, like `sc`"));
                }
            }
            if c.enabled {
                for ext in c.effective_extensions() {
                    if let Some(other) = owners.insert(ext.clone(), c.id.clone()) {
                        problems.push(format!("{who}: `.{ext}` is already handled by connector `{other}`"));
                    }
                }
            }
            if !(c.settings.is_null() || c.settings.is_object()) {
                problems.push(format!("{who}: settings must be a table, [connector.settings]"));
            }
            if c.control_dir.is_some() && c.kind != ConnectorKind::Solidcraft {
                problems.push(format!("{who}: control_dir is for a solidcraft connector"));
            }
            if c.kind != ConnectorKind::Export {
                if c.sidecar.is_some() {
                    problems.push(format!("{who}: sidecar is for an export connector"));
                }
                if c.auto_checkin {
                    problems.push(format!("{who}: auto_checkin is for an export connector"));
                }
            }
            match c.kind {
                ConnectorKind::Mcp => check_mcp(c, &who, &mut problems),
                kind => {
                    if c.url.is_some() || !c.command.is_empty() || c.profile.is_some() || !c.operations.is_empty() {
                        problems.push(format!("{who}: url, command, profile and operations are for an mcp connector, not {}", kind.name()));
                    }
                    if kind == ConnectorKind::Files || kind == ConnectorKind::Export {
                        if c.extensions.is_empty() && kind == ConnectorKind::Files {
                            problems.push(format!("{who}: a files connector needs its extensions"));
                        }
                        if c.extensions.is_empty() && kind == ConnectorKind::Export {
                            problems.push(format!("{who}: an export connector needs its extensions"));
                        }
                        if c.cli.is_some() {
                            problems.push(format!("{who}: cli is for solidcraft and camcraft connectors"));
                        }
                    }
                    if kind == ConnectorKind::Export {
                        match &c.sidecar {
                            None => problems.push(format!("{who}: an export connector needs [connector.sidecar] with suffix and sha256_field")),
                            Some(s) => check_sidecar(s, &c.extensions, &who, &mut problems),
                        }
                    }
                }
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(ConfigError { problems }) }
    }
}

/// The sidecar settings of an export connector: a suffix that makes a sidecar name, and the fields' names.
fn check_sidecar(s: &SidecarConfig, extensions: &[String], who: &str, problems: &mut Vec<String>) {
    let suffix = s.suffix.as_str();
    if !suffix.starts_with('.') || suffix.chars().count() < 2 || suffix.chars().any(|ch| matches!(ch, '/' | '\\' | ':') || ch.is_control()) {
        problems.push(format!("{who}: sidecar suffix `{suffix}` must start with a dot and hold no folder, like .fusion.json"));
    }
    let lower = suffix.to_ascii_lowercase();
    if let Some(ext) = extensions.iter().find(|e| lower.ends_with(&format!(".{e}"))) {
        problems.push(format!("{who}: sidecar suffix `{suffix}` ends in .{ext}, so a sidecar would count as an export itself"));
    }
    let fields = [("sha256_field", Some(s.sha256_field.as_str())), ("format", s.format.as_deref()), ("design_field", s.design_field.as_deref()), ("version_field", s.version_field.as_deref())];
    for (name, value) in fields {
        if value.is_some_and(|v| v.trim().is_empty()) {
            problems.push(format!("{who}: sidecar {name} is empty"));
        }
    }
}

fn check_mcp(c: &ConnectorConfig, who: &str, problems: &mut Vec<String>) {
    match (&c.url, c.command.is_empty()) {
        (Some(_), false) => problems.push(format!("{who}: give url or command, not both")),
        (None, true) => problems.push(format!("{who}: an mcp connector needs url (HTTP) or command (stdio)")),
        (Some(url), true) => {
            if !is_loopback_url(url) {
                problems.push(format!(
                    "{who}: url `{url}` must be on this computer (http:// or tcp:// on 127.0.0.1, localhost or [::1]; https isn't built in, and a server on this computer doesn't need it): the agent connects only to programs on this computer and to the PDM server"
                ));
            }
        }
        (None, false) => {}
    }
    if c.program.is_some() || c.cli.is_some() {
        problems.push(format!("{who}: program and cli are not for an mcp connector; use command to start a stdio server"));
    }
    match c.profile() {
        McpProfile::Mapped => {
            if c.operations.is_empty() {
                problems.push(format!("{who}: a mapped mcp connector needs at least one [connector.operations.<name>] with its tool"));
            }
            for (op, mapping) in &c.operations {
                if mapping.tool.trim().is_empty() {
                    problems.push(format!("{who}: operation {op} names no tool"));
                }
                if let Some(pointer) = &mapping.result
                    && !(pointer.is_empty() || pointer.starts_with('/'))
                {
                    problems.push(format!("{who}: operation {op}: result `{pointer}` must be a JSON pointer like /document/path"));
                }
            }
        }
        McpProfile::Plugin => {
            if !c.operations.is_empty() {
                problems.push(format!("{who}: a plugin serves pdm_connector_<operation> tools itself; leave operations out"));
            }
        }
    }
}

/// `http://` (Streamable HTTP) or `tcp://` (newline JSON over a socket) on 127.0.0.1, localhost or [::1].
/// `https://` is refused: the agent's HTTP client is built without TLS.
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("tcp://"));
    let Some(rest) = rest else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().map(|h| format!("[{h}]")).unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or("").to_ascii_lowercase()
    };
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_pdm_server_is_https_or_on_this_computer() {
        let with = |url: &str| toml::from_str::<AgentConfig>(&format!("[server]\nurl = \"{url}\"\n")).unwrap();
        assert!(with("https://pdm.example.com").validate().is_ok());
        assert!(with("http://127.0.0.1:18080").validate().is_ok());
        let e = with("http://pdm.example.com").validate().unwrap_err();
        assert!(e.to_string().contains("server.url"), "{e}");
        // No token in this file, and the old environment-variable setting is gone (M5).
        assert!(AgentConfig::from_toml("[server]\nurl = \"https://x\"\ntoken = \"no tokens in this file\"\n").is_err());
        assert!(AgentConfig::from_toml("[server]\nurl = \"https://x\"\ntoken_env = \"PDM_SERVER_TOKEN\"\n").is_err());
    }

    const SHOP: &str = r#"
local_root = "C:/PDM"

[[connector]]
id = "solidcraft"
kind = "solidcraft"

[[connector]]
id = "camcraft"
kind = "camcraft"
cli = "C:/Program Files/CamCraft/camcraft-cli.exe"

[[connector]]
id = "drawings"
kind = "files"
extensions = ["pdf", "dxf"]

[[connector]]
id = "fusion"
kind = "mcp"
url = "http://127.0.0.1:27182/mcp"
extensions = ["f3d"]

[connector.operations.open_documents]
tool = "fusion_documents"
result = "/documents"

[connector.operations.export]
tool = "fusion_export"
arguments = { file = "{target}", format = "{format}" }

[[connector]]
id = "router-cam"
kind = "mcp"
profile = "plugin"
command = ["C:/Tools/router-pdm-plugin.exe", "--stdio"]
extensions = ["crv"]
"#;

    /// The shop text with its absolute paths in this system's form: `C:/` on Windows, `/srv/`
    /// elsewhere.
    fn shop_for_this_system() -> String {
        SHOP.replace("C:/", if cfg!(windows) { "C:/" } else { "/srv/" })
    }

    #[test]
    fn a_full_shop_configuration_reads() {
        let c = AgentConfig::from_toml(&shop_for_this_system()).unwrap();
        assert_eq!(c.connectors.len(), 5);
        assert_eq!(c.connectors[0].effective_extensions(), vec!["sc", "solidcraft"]);
        assert_eq!(c.connectors[1].effective_extensions(), vec!["camproj"]);
        let fusion = &c.connectors[3];
        assert_eq!(fusion.profile(), McpProfile::Mapped);
        assert_eq!(fusion.operations[&Operation::OpenDocuments].result.as_deref(), Some("/documents"));
        assert_eq!(fusion.operations[&Operation::Export].arguments, json!({"file": "{target}", "format": "{format}"}));
        assert_eq!(c.connectors[4].profile(), McpProfile::Plugin);
    }

    #[test]
    fn the_post_menu_settings_are_read() {
        let c = AgentConfig::from_toml("post_dir = \"C:/CNC/Posted\"\nprogram_extension = \"sbp\"\n").unwrap();
        assert_eq!(c.post_dir.as_deref(), Some(Path::new("C:/CNC/Posted")));
        assert_eq!(c.program_extension.as_deref(), Some("sbp"));
        let none = AgentConfig::default_config();
        assert!(none.post_dir.is_none() && none.program_extension.is_none());
    }

    #[test]
    fn the_cam_queue_and_runner_sections_read_with_their_defaults() {
        let c = AgentConfig::from_toml("cam_jobs_dir = \"CAM\"\n[cam]\nrunner_pool = \"cam\"\n[runner]\npool = \"cam\"\n").unwrap();
        assert_eq!(c.cam.unwrap().runner_pool.as_deref(), Some("cam"));
        let runner = c.runner.unwrap();
        assert_eq!(runner.pool, "cam");
        assert_eq!(runner.kinds, vec!["cam.build", "cam.sheet"]);
        assert_eq!((runner.every_seconds, runner.lease_seconds), (15, 1800));
        let c = AgentConfig::from_toml("cam_jobs_dir = \"CAM\"\n[runner]\npool = \"cam\"\nkinds = [\"cam.sheet\"]\nevery_seconds = 30\nlease_seconds = 600\n").unwrap();
        let runner = c.runner.unwrap();
        assert_eq!((runner.kinds, runner.every_seconds, runner.lease_seconds), (vec!["cam.sheet".to_string()], 30, 600));
        assert!(AgentConfig::from_toml("cam_jobs_dir = \"CAM\"\n").unwrap().runner.is_none());
    }

    #[test]
    fn the_runner_needs_a_cam_folder_and_known_kinds_and_ranges() {
        let no_folder = problems("[runner]\npool = \"cam\"\n");
        assert!(no_folder.iter().any(|p| p.contains("[runner] needs cam_jobs_dir")), "{no_folder:?}");
        let text = |extra: &str| format!("cam_jobs_dir = \"CAM\"\n[runner]\npool = \"cam\"\n{extra}\n");
        for (extra, want) in [
            ("kinds = [\"cam.post\"]", "`cam.post` is not a kind"),
            ("kinds = []", "needs at least one kind"),
            ("every_seconds = 4", "every_seconds 4 must be from 5 to 3600"),
            ("every_seconds = 3601", "every_seconds 3601"),
            ("lease_seconds = 59", "lease_seconds 59 must be from 60 to 3600"),
        ] {
            let got = problems(&text(extra));
            assert!(got.iter().any(|p| p.contains(want)), "{extra}: {got:?}");
        }
        let bad_pool = problems("cam_jobs_dir = \"CAM\"\n[runner]\npool = \"-cam\"\n");
        assert!(bad_pool.iter().any(|p| p.contains("[runner] pool")), "{bad_pool:?}");
        assert!(problems("cam_jobs_dir = \"CAM\"\n[cam]\nrunner_pool = \"Cam Pool\"\n").iter().any(|p| p.contains("[cam] runner_pool")));
        assert!(AgentConfig::from_toml("cam_jobs_dir = \"CAM\"\n[runner]\npool = \"cam\"\nkinds = [\"cam.build\"]\nmystery = 1\n").is_err());
    }

    #[test]
    fn pool_names_follow_the_server_rules() {
        for ok in ["cam", "cam-1", "shop.cam_2", "0cam"] {
            assert!(valid_pool(ok).is_ok(), "{ok}");
        }
        assert!(valid_pool(&"a".repeat(64)).is_ok());
        for bad in ["", "-cam", ".cam", "CAM", "cam pool", "cam/1", &"a".repeat(65)] {
            assert!(valid_pool(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn no_file_means_solidcraft_only() {
        let c = AgentConfig::default_config();
        c.validate().unwrap();
        assert_eq!(c.enabled().count(), 1);
    }

    fn problems(text: &str) -> Vec<String> {
        AgentConfig::from_toml(text).unwrap_err().problems
    }

    #[test]
    fn a_file_with_a_byte_order_mark_reads() {
        // Notepad on Windows can save a UTF-8 file with a byte order mark.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent.toml");
        std::fs::write(&file, "\u{feff}[[connector]]\nid = \"drawings\"\nkind = \"files\"\nextensions = [\"pdf\"]\n").unwrap();
        let c = AgentConfig::load(&file).unwrap();
        assert_eq!(c.connectors[0].id, "drawings");
    }

    #[test]
    fn a_tilde_is_the_users_own_folder() {
        let home = if cfg!(windows) { Path::new(r"C:\Users\pe") } else { Path::new("/home/pe") };
        let c = AgentConfig::from_toml_with_home(
            r#"
local_root = "~/PDM"
floor_dir = '~\PDM Floor'
[[connector]]
id = "camcraft"
kind = "camcraft"
cli = "~/AppData/Local/Programs/camcraft/camcraft-cli.exe"
[connector.settings.sheet]
template = "~/PDM/Shop/Router Sheet.camproj"
coolant = "off"
"#,
            Some(home),
        )
        .unwrap();
        assert_eq!(c.local_root.as_deref(), Some(home.join("PDM").as_path()));
        assert_eq!(c.floor_dir.as_deref(), Some(home.join("PDM Floor").as_path()));
        assert_eq!(c.connectors[0].cli.as_deref(), Some(home.join("AppData").join("Local").join("Programs").join("camcraft").join("camcraft-cli.exe").as_path()));
        assert_eq!(c.connectors[0].settings["sheet"]["template"], home.join("PDM").join("Shop").join("Router Sheet.camproj").display().to_string());
        assert_eq!(c.connectors[0].settings["sheet"]["coolant"], "off", "other text is left alone");
        // A ~ in the middle is just a character; with no user folder known, each ~ path is named.
        let odd = if cfg!(windows) { "C:/a~b" } else { "/srv/a~b" };
        let c = AgentConfig::from_toml_with_home(&format!("local_root = '{odd}'"), Some(home)).unwrap();
        assert_eq!(c.local_root.as_deref(), Some(Path::new(odd)));
        let e = AgentConfig::from_toml_with_home("local_root = '~/PDM'\nfloor_dir = '~/F'", None).unwrap_err().problems.join("\n");
        assert!(e.contains("local_root") && e.contains("floor_dir") && e.contains("USERPROFILE"), "{e}");
    }

    #[test]
    fn mistakes_are_named() {
        let p = problems(
            r#"
local_root = "relative/path"
[[connector]]
id = "A"
kind = "files"
extensions = [".PDF"]
[[connector]]
id = "sc"
kind = "solidcraft"
url = "http://127.0.0.1:1/mcp"
[[connector]]
id = "sc"
kind = "solidcraft"
"#,
        );
        let all = p.join("\n");
        assert!(all.contains("local_root"), "{all}");
        assert!(all.contains("an id is lower-case"), "{all}");
        assert!(all.contains("lower case with no dot"), "{all}");
        assert!(all.contains("are for an mcp connector"), "{all}");
        assert!(all.contains("the id is used twice"), "{all}");
        assert!(all.contains("already handled by connector `sc`"), "{all}");
    }

    #[test]
    fn mcp_endpoints_stay_on_this_computer() {
        let p = problems("[[connector]]\nid = \"x\"\nkind = \"mcp\"\nurl = \"https://mcp.example.com/fusion\"\n[connector.operations.open]\ntool = \"t\"\n");
        assert!(p.iter().any(|m| m.contains("must be on this computer")), "{p:?}");
        assert!(is_loopback_url("http://127.0.0.1:27182/mcp"));
        assert!(is_loopback_url("http://localhost:9000"));
        assert!(is_loopback_url("http://[::1]:9000/mcp"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.example/mcp"));
        assert!(!is_loopback_url("http://user@127.0.0.1/"));
        assert!(!is_loopback_url("ftp://127.0.0.1/"));
        assert!(is_loopback_url("tcp://127.0.0.1:7979"));
        assert!(!is_loopback_url("https://127.0.0.1:27182/mcp"), "no TLS in the client");
        assert!(!is_loopback_url("tcp://10.0.0.5:7979"));
    }

    #[test]
    fn mcp_needs_one_endpoint_and_a_mapping_unless_it_is_a_plugin() {
        let p = problems("[[connector]]\nid = \"x\"\nkind = \"mcp\"\n");
        assert!(p.iter().any(|m| m.contains("needs url (HTTP) or command (stdio)")), "{p:?}");
        assert!(p.iter().any(|m| m.contains("needs at least one")), "{p:?}");
        let p = problems(
            "[[connector]]\nid = \"x\"\nkind = \"mcp\"\nprofile = \"plugin\"\ncommand = [\"p.exe\"]\n[connector.operations.open]\ntool = \"t\"\n",
        );
        assert!(p.iter().any(|m| m.contains("leave operations out")), "{p:?}");
        // An operation name that isn't one of ours is refused when read.
        let p = problems("[[connector]]\nid = \"x\"\nkind = \"mcp\"\ncommand = [\"p\"]\n[connector.operations.make_coffee]\ntool = \"t\"\n");
        assert!(!p.is_empty());
    }

    #[test]
    fn a_disabled_connector_doesnt_claim_its_extensions() {
        let c = AgentConfig::from_toml(
            "[[connector]]\nid = \"a\"\nkind = \"files\"\nextensions = [\"pdf\"]\nenabled = false\n[[connector]]\nid = \"b\"\nkind = \"files\"\nextensions = [\"pdf\"]\n",
        )
        .unwrap();
        assert_eq!(c.enabled().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
    }

    const EXPORTS: &str = r#"
[[connector]]
id = "cad-export"
kind = "export"
extensions = ["step", "stp"]
auto_checkin = true
[connector.sidecar]
suffix = ".fusion.json"
format = "pdm-sidecar/1"
sha256_field = "step_sha256"
design_field = "fusion_file_id"
version_field = "fusion_version"

[[connector]]
id = "iges-export"
kind = "export"
extensions = ["iges"]
[connector.sidecar]
suffix = ".sc.json"
sha256_field = "sha256"
"#;

    #[test]
    fn an_export_connector_reads() {
        let c = AgentConfig::from_toml(EXPORTS).unwrap();
        let e = &c.connectors[0];
        assert_eq!(e.kind, ConnectorKind::Export);
        assert_eq!(e.kind.name(), "export");
        assert_eq!(e.extensions, vec!["step", "stp"]);
        assert!(e.auto_checkin);
        assert_eq!(
            e.sidecar,
            Some(SidecarConfig {
                suffix: ".fusion.json".into(),
                format: Some("pdm-sidecar/1".into()),
                sha256_field: "step_sha256".into(),
                design_field: Some("fusion_file_id".into()),
                version_field: Some("fusion_version".into()),
            })
        );
        let plain = &c.connectors[1];
        assert!(!plain.auto_checkin);
        assert_eq!(plain.sidecar.as_ref().map(|s| s.format.clone()), Some(None));
    }

    #[test]
    fn export_mistakes_are_named() {
        let all = |text: &str| problems(text).join("\n");
        let no_sidecar = all("[[connector]]\nid = \"x\"\nkind = \"export\"\nextensions = [\"step\"]\n");
        assert!(no_sidecar.contains("an export connector needs [connector.sidecar] with suffix and sha256_field"), "{no_sidecar}");
        let no_ext = all("[[connector]]\nid = \"x\"\nkind = \"export\"\n[connector.sidecar]\nsuffix = \".s.json\"\nsha256_field = \"h\"\n");
        assert!(no_ext.contains("an export connector needs its extensions"), "{no_ext}");
        let on_files = all("[[connector]]\nid = \"x\"\nkind = \"files\"\nextensions = [\"pdf\"]\n[connector.sidecar]\nsuffix = \".s.json\"\nsha256_field = \"h\"\n");
        assert!(on_files.contains("sidecar is for an export connector"), "{on_files}");
        let auto_on_solid = all("[[connector]]\nid = \"x\"\nkind = \"solidcraft\"\nauto_checkin = true\n");
        assert!(auto_on_solid.contains("auto_checkin is for an export connector"), "{auto_on_solid}");
        let no_dot = all("[[connector]]\nid = \"x\"\nkind = \"export\"\nextensions = [\"step\"]\n[connector.sidecar]\nsuffix = \"fusion.json\"\nsha256_field = \"h\"\n");
        assert!(no_dot.contains("must start with a dot and hold no folder"), "{no_dot}");
        let same_ext = all("[[connector]]\nid = \"x\"\nkind = \"export\"\nextensions = [\"json\"]\n[connector.sidecar]\nsuffix = \".fusion.json\"\nsha256_field = \"h\"\n");
        assert!(same_ext.contains("ends in .json, so a sidecar would count as an export itself"), "{same_ext}");
        let blank = all("[[connector]]\nid = \"x\"\nkind = \"export\"\nextensions = [\"step\"]\n[connector.sidecar]\nsuffix = \".s.json\"\nsha256_field = \" \"\n");
        assert!(blank.contains("sidecar sha256_field is empty"), "{blank}");
    }

    #[test]
    fn the_lease_watch_is_on_unless_the_configuration_turns_it_off() {
        assert!(AgentConfig::default().lease_watch);
        assert!(AgentConfig::default_config().lease_watch);
        assert!(AgentConfig::from_toml("").unwrap().lease_watch);
        assert!(!AgentConfig::from_toml("lease_watch = false").unwrap().lease_watch);
        assert!(AgentConfig::from_toml("lease_watch = \"no\"").is_err());
    }

    #[test]
    fn the_design_properties_are_on_unless_the_configuration_turns_them_off() {
        assert!(AgentConfig::default().design_properties);
        assert!(AgentConfig::default_config().design_properties);
        assert!(AgentConfig::from_toml("").unwrap().design_properties);
        assert!(!AgentConfig::from_toml("design_properties = false").unwrap().design_properties);
        assert!(AgentConfig::from_toml("design_properties = \"no\"").is_err());
    }

    #[test]
    fn the_import_skip_list_is_the_default_unless_the_configuration_sets_it() {
        let default: Vec<String> = ["*.bak", "~$*", ".*", "Thumbs.db", "desktop.ini"].iter().map(|p| p.to_string()).collect();
        assert_eq!(AgentConfig::default().import_skip, default);
        assert_eq!(AgentConfig::default_config().import_skip, default);
        assert_eq!(AgentConfig::from_toml("").unwrap().import_skip, default);
        assert!(AgentConfig::from_toml("import_skip = []").unwrap().import_skip.is_empty());
    }

    #[test]
    fn the_design_references_are_on_unless_the_configuration_turns_them_off() {
        assert!(AgentConfig::default().design_references);
        assert!(AgentConfig::default_config().design_references);
        assert!(AgentConfig::from_toml("").unwrap().design_references);
        assert!(!AgentConfig::from_toml("design_references = false").unwrap().design_references);
        assert!(AgentConfig::from_toml("design_references = \"no\"").is_err());
    }

    #[test]
    fn the_rebuilt_bodies_setting_is_warn_unless_the_connector_refuses() {
        let solidcraft = |extra: &str| format!("[[connector]]\nid = \"sc\"\nkind = \"solidcraft\"\n{extra}");
        let read = |extra: &str| AgentConfig::from_toml(&solidcraft(extra)).unwrap().connectors[0].rebuilt_bodies;
        assert_eq!(read(""), RebuiltBodies::Warn);
        assert_eq!(read("rebuilt_bodies = \"warn\"\n"), RebuiltBodies::Warn);
        assert_eq!(read("rebuilt_bodies = \"refuse\"\n"), RebuiltBodies::Refuse);
        assert_eq!(AgentConfig::default_config().connectors[0].rebuilt_bodies, RebuiltBodies::Warn);
        assert!(AgentConfig::from_toml(&solidcraft("rebuilt_bodies = \"stop\"\n")).is_err());
    }

    #[test]
    fn the_solidcraft_panel_is_on_unless_the_configuration_turns_it_off() {
        assert!(AgentConfig::default().solidcraft_panel);
        assert!(AgentConfig::default_config().solidcraft_panel);
        assert!(AgentConfig::from_toml("").unwrap().solidcraft_panel);
        assert!(!AgentConfig::from_toml("solidcraft_panel = false").unwrap().solidcraft_panel);
        assert!(AgentConfig::from_toml("solidcraft_panel = \"no\"").is_err());
    }

    #[test]
    fn the_shop_folder_is_a_project_path_apart_from_the_jobs() {
        let c = AgentConfig::from_toml("shop_dir = \"Shop\"\ncam_jobs_dir = \"CAM\"\n").unwrap();
        assert_eq!(c.shop_dir.as_deref(), Some("Shop"));
        for bad in ["shop_dir = \"../Shop\"", "shop_dir = \"CAM/Shop\"\ncam_jobs_dir = \"CAM\""] {
            assert!(AgentConfig::from_toml(bad).is_err(), "{bad}");
        }
        // The same folder spelled in other letters, where names ignore case.
        if cfg!(any(windows, target_os = "macos")) {
            assert!(AgentConfig::from_toml("shop_dir = \"cam\"\ncam_jobs_dir = \"CAM\"").is_err());
        }
    }
}
