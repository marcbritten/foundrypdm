//! SolidCraft as an `pdm_agent_core` connector.
//!
//! - **Channel on** (the usual case): open designs (read-only too) in the running window, list the
//!   open tabs with their unsaved flags.
//! - **Channel off:** open by launching `solidcraft <file>`, which hands the file to a running
//!   window (unless that window was started with `--control`) or starts SolidCraft. No read-only
//!   open and no list of tabs until the channel is on (or R4's `--read-only` lands upstream).
//! - **Always:** SolidCraft's lock-file convention for the folder watcher, and the PDM's design
//!   stamp in `.sc` files (read here, written with `solidcraft-cli`; see [`crate::stamp`]).
//! - **Always:** the connector exports a design to one flat STEP file. It lists the bodies
//!   with `inspect.measure`, then writes every body with `file.export_step`, that bodies list and
//!   SolidCraft's face names. From SolidCraft 0.74.0, `file.export` with a bodies list writes a
//!   design with components as a STEP assembly, which a CAM program may not import.
//!
//! `ui.documents` gives each tab's name and unsaved flag but not its file, so a listed document has
//! no path. The agent follows the channel's events (`control.subscribe`, SolidCraft 0.57.0) and reads
//! `ui.documents` again after each one. Reads wait at most 10 s. After a failed connect the connector
//! waits 15 s before it tries again. The opened and saved events carry paths, but the agent does not
//! use them yet.

use crate::channel::{self, ChannelError, Connection, Endpoint};
use crate::lockfile::SolidCraftLocks;
use crate::rebuilt::{self, Rebuilt};
use crate::split::flow::{InstalledCli, SplitCli};
use pdm_agent_core::config::{ConnectorConfig, RebuiltBodies};
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, OpenDocument, Operation, Reopen, Result};
use pdm_agent_core::lock::LockConvention;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a read waits for its reply. The channel answers a slow request on its own after 60 s.
const READ_WAIT: Duration = Duration::from_secs(10);
/// After a failed connect, how long the connector waits before it tries again.
const RETRY_AFTER: Duration = Duration::from_secs(15);
/// How long a STEP export may take before it is stopped.
const EXPORT_LIMIT: Duration = Duration::from_secs(600);

pub struct SolidCraftConnector {
    info: ConnectorInfo,
    /// What to launch when the channel is off.
    program: PathBuf,
    /// The control folder, when not the default.
    control_dir: Option<PathBuf>,
    /// `solidcraft-cli`, which writes the design stamp.
    cli: PathBuf,
    /// What the flat STEP copy does with a design that the CLI rebuilt with another shape.
    rebuilt_bodies: RebuiltBodies,
    conn: Option<Connection>,
    /// Whether the open connection has subscribed to the program's events.
    subscribed: bool,
    /// The port of the open connection.
    port: Option<u16>,
    /// When the last connect failed, whether that error meant "channel off", and its text.
    failed: Option<(Instant, bool, String)>,
}

impl SolidCraftConnector {
    pub fn from_config(config: &ConnectorConfig) -> SolidCraftConnector {
        SolidCraftConnector {
            info: ConnectorInfo { id: config.id.clone(), kind: config.kind.name().into(), extensions: config.effective_extensions() },
            program: config.program.clone().unwrap_or_else(|| PathBuf::from("solidcraft")),
            control_dir: config.control_dir.clone(),
            cli: config.cli.clone().unwrap_or_else(|| PathBuf::from("solidcraft-cli")),
            rebuilt_bodies: config.rebuilt_bodies,
            conn: None,
            subscribed: false,
            port: None,
            failed: None,
        }
    }

    fn endpoint(&self) -> std::result::Result<Endpoint, ChannelError> {
        let token = std::env::var("SOLIDCRAFT_CONTROL_TOKEN").ok();
        match &self.control_dir {
            Some(dir) => channel::discover_in(dir, token),
            None => channel::discover(),
        }
    }

    /// Run `f` on the channel, connecting first when needed. A connection that fails is dropped,
    /// so the next call finds the app again (it may have restarted on a new port and token).
    fn with_channel<T>(&mut self, f: impl FnOnce(&mut Connection) -> std::result::Result<T, ChannelError>) -> std::result::Result<T, ChannelError> {
        if self.conn.is_none() {
            // After a failed connect, wait before the next try instead of connecting on every call.
            if let Some((at, off, text)) = &self.failed
                && at.elapsed() < RETRY_AFTER
            {
                return Err(if *off { ChannelError::NotRunning(text.clone()) } else { ChannelError::Protocol(text.clone()) });
            }
            let connected = self.endpoint().and_then(|endpoint| {
                let mut c = Connection::connect(&endpoint)?;
                c.set_reply_wait(READ_WAIT);
                c.revision()?;
                Ok((c, endpoint.port))
            });
            match connected {
                Ok((c, port)) => {
                    self.conn = Some(c);
                    self.port = Some(port);
                    self.subscribed = false;
                    self.failed = None;
                }
                Err(e) => {
                    self.failed = Some((Instant::now(), is_off(&e), e.to_string()));
                    return Err(e);
                }
            }
        }
        let result = match self.conn.as_mut() {
            Some(c) => f(c),
            None => Err(ChannelError::NotRunning("no connection".into())),
        };
        // Keep the connection only after a plain refusal. After "still running" it would answer
        // "busy" until that request ends, so a new connection is better.
        if let Err(e) = &result
            && !matches!(e, ChannelError::Refused(_))
        {
            self.conn = None;
            self.subscribed = false;
            self.port = None;
        }
        result
    }

    fn channel_on(&mut self) -> std::result::Result<(), ChannelError> {
        self.with_channel(|c| c.revision().map(|_| ()))
    }

    fn launch(&self, path: &Path) -> Result<()> {
        Command::new(&self.program)
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| ConnectorError::Failed(format!("couldn't start {}: {e}", self.program.display())))
    }
}

/// A channel error as a connector error: "channel off" narrows what is offered; anything else is
/// SolidCraft's own answer.
fn to_connector(e: ChannelError, op: Operation) -> ConnectorError {
    match e {
        ChannelError::NotRunning(_) | ChannelError::NoToken(_) => {
            ConnectorError::Unsupported(op, format!("it needs SolidCraft's control channel ({e})"))
        }
        other => ConnectorError::Failed(other.to_string()),
    }
}

fn is_off(e: &ChannelError) -> bool {
    matches!(e, ChannelError::NotRunning(_) | ChannelError::NoToken(_))
}

impl Connector for SolidCraftConnector {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }

    fn operations(&mut self) -> BTreeSet<Operation> {
        // The export runs `solidcraft-cli`, a separate program, so it is offered without the channel.
        let mut ops: BTreeSet<Operation> = [Operation::Open, Operation::Export].into_iter().collect();
        if self.channel_on().is_ok() {
            ops.extend([Operation::OpenReadOnly, Operation::OpenDocuments]);
        }
        ops
    }

    fn status(&mut self) -> ConnectorStatus {
        match self.channel_on() {
            Ok(()) => ConnectorStatus::Ready,
            Err(e) if is_off(&e) => ConnectorStatus::Limited(format!(
                "{e}. Designs open by launching SolidCraft, and the folder watcher follows saves"
            )),
            Err(e) => ConnectorStatus::Limited(format!("the control channel didn't answer: {e}")),
        }
    }

    fn reachable_pid(&mut self) -> Option<u32> {
        let port = match self.port {
            Some(port) => port,
            None => self.endpoint().ok()?.port,
        };
        let dir = match &self.control_dir {
            Some(dir) => dir.clone(),
            None => channel::control_dir()?,
        };
        let text = std::fs::read_to_string(dir.join(format!("{port}.pid")))
            .or_else(|_| std::fs::read_to_string(dir.join("current.pid")))
            .ok()?;
        read_pid(&text)
    }

    #[cfg(windows)]
    fn other_windows(&mut self) -> Option<Vec<u32>> {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: the agent runs without a console, so tasklist must not open one.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let file = self.program.file_name()?.to_string_lossy().to_string();
        let image = if self.program.extension().is_some() { file } else { format!("{file}.exe") };
        let output = Command::new("tasklist")
            .args(["/FO", "CSV", "/NH", "/FI"])
            .arg(format!("IMAGENAME eq {image}"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let reachable = self.reachable_pid();
        let mut pids = parse_tasklist(&String::from_utf8_lossy(&output.stdout));
        pids.retain(|pid| Some(*pid) != reachable);
        Some(pids)
    }

    fn documents_changed(&mut self) -> Option<bool> {
        let was_subscribed = self.subscribed;
        let mut subscribed_now = false;
        let result = self.with_channel(|c| {
            if !was_subscribed {
                c.subscribe()?;
                subscribed_now = true;
            }
            let mut changed = false;
            while c.next_event(Duration::from_millis(1))?.is_some() {
                changed = true;
            }
            Ok(subscribed_now || changed)
        });
        match result {
            Ok(changed) => {
                if subscribed_now && self.conn.is_some() {
                    self.subscribed = true;
                }
                Some(changed)
            }
            // The caller reads the documents again, and gets the error from there.
            Err(_) => Some(true),
        }
    }

    fn disconnect(&mut self) {
        self.conn = None;
        self.subscribed = false;
        self.port = None;
    }

    fn reopen_writable(&mut self, path: &Path) -> Reopen {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let lock_open = |p: &Path| {
            let locks = SolidCraftLocks;
            locks.read(&locks.lock_for(p)).is_open(now)
        };
        match self.with_channel(|c| crate::reopen::reopen_writable(c, path, cfg!(windows), &lock_open)) {
            // Not in the window that the channel reaches: another window may have it open read-only.
            Ok(Reopen::NotOpen) if self.other_windows().is_some_and(|pids| !pids.is_empty()) => {
                Reopen::CannotTell("another SolidCraft window may have the design open".into())
            }
            Ok(step) => step,
            Err(e) if is_off(&e) => match self.other_windows() {
                Some(pids) if pids.is_empty() => Reopen::Nothing,
                _ => Reopen::CannotTell(e.to_string()),
            },
            Err(e) => Reopen::CannotTell(e.to_string()),
        }
    }

    fn design_stamp(&self) -> Option<Arc<dyn pdm_agent_core::stamp::DesignStamp>> {
        Some(Arc::new(crate::stamp::SolidCraftStamp::new(self.cli.clone(), self.info.extensions.clone())))
    }

    fn design_properties(&self) -> Option<Arc<dyn pdm_agent_core::props::DesignProperties>> {
        Some(Arc::new(crate::props::SolidCraftProperties::new(self.cli.clone(), self.info.extensions.clone())))
    }

    fn body_boxes(&self) -> Option<Arc<dyn pdm_agent_core::place::BodyBoxes>> {
        Some(Arc::new(crate::measure::CliBodyBoxes { cli: self.cli.clone(), limit: EXPORT_LIMIT, rebuilt_bodies: self.rebuilt_bodies }))
    }

    fn design_links(&self) -> Option<Arc<dyn pdm_agent_core::links::DesignLinks>> {
        Some(Arc::new(crate::links::SolidCraftLinks::new(self.info.extensions.clone())))
    }

    fn lock_convention(&self) -> Option<Arc<dyn LockConvention>> {
        Some(Arc::new(SolidCraftLocks))
    }

    fn open_documents(&mut self) -> Result<Vec<OpenDocument>> {
        let v = self.with_channel(|c| c.documents()).map_err(|e| to_connector(e, Operation::OpenDocuments))?;
        Ok(parse_documents(&v))
    }

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        let op = if read_only { Operation::OpenReadOnly } else { Operation::Open };
        let result = self.with_channel(|c| {
            // A document open may take longer than a read, so it gets the longer wait.
            c.set_reply_wait(channel::REPLY_WAIT);
            let opened = c.open(path, read_only);
            c.set_reply_wait(READ_WAIT);
            opened
        });
        match result {
            Ok(_) => Ok(()),
            Err(e) if is_off(&e) && !read_only => self.launch(path),
            Err(e) if is_off(&e) => Err(ConnectorError::Unsupported(
                op,
                format!("a read-only open needs SolidCraft's control channel, or `--read-only` (proposed upstream as R4): {e}"),
            )),
            Err(e) => Err(to_connector(e, op)),
        }
    }

    /// Export the design as one flat STEP file. With the `refuse` setting, a design that the CLI rebuilt with
    /// another shape gives no STEP file. Otherwise the export goes on. Without a bodies list, `solidcraft-cli` writes an
    /// assembly STEP file for a design with components, and a CAM program can place such a part at
    /// its component's origin. With the list, `file.export_step` puts each body where the design puts
    /// it. `file.export` with the list did the same before SolidCraft 0.74.0, and writes an assembly
    /// from 0.74.0. An empty list would write the assembly file, so the export never sends one.
    fn export(&mut self, source: &Path, target: &Path, format: &str) -> Result<()> {
        if !matches!(format.to_ascii_lowercase().as_str(), "step" | "stp") {
            return Err(ConnectorError::Unsupported(Operation::Export, format!("solidcraft-cli here writes STEP only, not {format}")));
        }
        if !source.is_file() {
            return Err(ConnectorError::Failed(format!("{} isn't there", source.display())));
        }
        // The CLI does not make the target's folder.
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| ConnectorError::Failed(format!("{}: {e}", dir.display())))?;
        }
        // The script names the path, so the CLI gets an absolute one.
        let target = std::path::absolute(target).map_err(|e| ConnectorError::Failed(format!("{}: {e}", target.display())))?;
        let Some(file_name) = target.file_name() else {
            return Err(ConnectorError::Failed(format!("{} is not a file name", target.display())));
        };
        let work = target.with_file_name(format!(".{}.work", file_name.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&work);
        let result = self.export_flat(source, &target, &work);
        let _ = std::fs::remove_dir_all(&work);
        result
    }
}

impl SolidCraftConnector {
    /// The two runs of the export: list the bodies, then write them all to `target`. Each run
    /// gets its own folder under `work`. The list run also gives what the CLI rebuilt differently.
    /// With the `refuse` setting, a changed body stops the export before any file is written.
    fn export_flat(&self, source: &Path, target: &Path, work: &Path) -> Result<()> {
        let cli = InstalledCli { program: self.cli.clone(), limit: EXPORT_LIMIT, rebuilt_bodies: self.rebuilt_bodies };
        let list_dir = work.join("list");
        std::fs::create_dir_all(&list_dir).map_err(|e| ConnectorError::Failed(format!("{}: {e}", list_dir.display())))?;
        let (listed, rebuilt_lines) = cli
            .run_rebuilt(source, &[json!({"command": "inspect.measure", "params": {"names_only": true}})], &list_dir)
            .map_err(|why| ConnectorError::Failed(format!("{} could not list the bodies of {}: {why}", self.cli.display(), source.display())))?;
        let sketches = std::fs::read(source).map(|b| rebuilt::sketch_names(&b)).unwrap_or_default();
        let rebuilt = Rebuilt::sort(rebuilt_lines, &sketches);
        if rebuilt.changes_bodies() && self.rebuilt_bodies == RebuiltBodies::Refuse {
            let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| source.display().to_string());
            return Err(ConnectorError::Failed(rebuilt.note(
                &name,
                "The connector setting rebuilt_bodies is \"refuse\", so the agent made no STEP copy.",
                crate::rebuilt::WHAT_TO_DO,
            )));
        }
        let names = export_bodies(&listed)
            .map_err(|why| ConnectorError::Failed(format!("{} could not export {} to STEP: {why}", self.cli.display(), source.display())))?;
        let export_dir = work.join("export");
        std::fs::create_dir_all(&export_dir).map_err(|e| ConnectorError::Failed(format!("{}: {e}", export_dir.display())))?;
        cli.run(source, &[export_command(target, &names)], &export_dir)
            .map_err(|why| ConnectorError::Failed(format!("{} could not export {} to STEP: {why}", self.cli.display(), source.display())))?;
        if !target.is_file() {
            return Err(ConnectorError::Failed(format!("{} wrote no STEP file at {}", self.cli.display(), target.display())));
        }
        Ok(())
    }
}

/// The body names of an `inspect.measure` result, each name once, in the order given. Entries
/// without a `name` are skipped. Err: why there is no list to export.
pub fn export_bodies(results: &[Value]) -> std::result::Result<Vec<String>, String> {
    let bodies = results
        .first()
        .and_then(|r| r.get("bodies"))
        .and_then(Value::as_array)
        .ok_or_else(|| "it gave no body list".to_string())?;
    let mut names: Vec<String> = Vec::new();
    for name in bodies.iter().filter_map(|b| b.get("name").and_then(Value::as_str)) {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    if names.is_empty() {
        return Err("the design has no bodies".to_string());
    }
    Ok(names)
}

/// The `file.export_step` command that writes the named bodies to `target` as one flat STEP file,
/// with SolidCraft's face names. `file.export` with a bodies list writes an assembly from SolidCraft
/// 0.74.0. `file.export_step` with the list writes a flat file in 0.58.0 to 0.76.0.
pub fn export_command(target: &Path, bodies: &[String]) -> Value {
    json!({"command": "file.export_step", "params": {"path": target.display().to_string(), "bodies": bodies, "persistent_face_names": true}})
}

/// The process id a `<port>.pid` or `current.pid` file holds: its first word. A start time may follow it.
pub fn read_pid(text: &str) -> Option<u32> {
    text.split_whitespace().next()?.parse().ok()
}

/// The process ids in `tasklist /FO CSV /NH` output: the second field of each quoted row. Other
/// lines (an `INFO:` line when nothing matches) are skipped.
#[cfg(any(windows, test))]
pub fn parse_tasklist(text: &str) -> Vec<u32> {
    text.lines().filter(|line| line.starts_with('"')).filter_map(|line| line.split("\",\"").nth(1)?.parse().ok()).collect()
}

/// `ui.documents`: `{documents: [{name, dirty, drawing}], active, read_only, ...}`.
fn parse_documents(v: &Value) -> Vec<OpenDocument> {
    let active = v.get("active").and_then(Value::as_u64);
    let active_read_only = v.get("read_only").and_then(Value::as_bool);
    v.get("documents")
        .and_then(Value::as_array)
        .map(|docs| {
            docs.iter()
                .enumerate()
                .map(|(i, d)| {
                    let is_active = active == Some(i as u64);
                    OpenDocument {
                        name: d.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        path: None,
                        dirty: d.get("dirty").and_then(Value::as_bool),
                        read_only: if is_active { active_read_only } else { None },
                        active: is_active,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tabs_parse_with_the_active_ones_read_only_flag() {
        let v = json!({"documents": [{"name": "A", "dirty": false, "drawing": null}, {"name": "B", "dirty": true, "drawing": null}], "active": 1, "read_only": true});
        let docs = parse_documents(&v);
        assert_eq!(docs.len(), 2);
        assert_eq!((docs[0].name.as_str(), docs[0].dirty, docs[0].read_only, docs[0].active), ("A", Some(false), None, false));
        assert_eq!((docs[1].name.as_str(), docs[1].dirty, docs[1].read_only, docs[1].active), ("B", Some(true), Some(true), true));
        assert!(parse_documents(&json!({})).is_empty());
    }

    #[test]
    fn a_pid_file_gives_its_first_word() {
        assert_eq!(read_pid("2416"), Some(2416));
        assert_eq!(read_pid("2416\n"), Some(2416));
        assert_eq!(read_pid("2416 1733500000"), Some(2416));
        assert_eq!(read_pid(""), None);
        assert_eq!(read_pid("x"), None);
    }

    #[test]
    fn tasklist_rows_give_the_process_ids() {
        let text = "\"solidcraft.exe\",\"17560\",\"Console\",\"1\",\"250,000 K\"\r\n\"solidcraft.exe\",\"2416\",\"Console\",\"1\",\"240,000 K\"\r\n";
        assert_eq!(parse_tasklist(text), vec![17560, 2416]);
        assert!(parse_tasklist("INFO: No tasks are running which match the specified criteria.\r\n").is_empty());
    }

    /// A connector whose `solidcraft-cli` is `cli`, from a configuration file.
    #[allow(clippy::unwrap_used)]
    fn connector_with_cli(cli: &str) -> SolidCraftConnector {
        let c = pdm_agent_core::config::AgentConfig::from_toml(&format!("[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\ncli = '{cli}'\n")).unwrap();
        SolidCraftConnector::from_config(&c.connectors[0])
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_export_is_offered_with_no_channel() {
        let mut c = connector_with_cli("C:/no/such/solidcraft-cli.exe");
        assert!(c.operations().contains(&Operation::Export));
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn only_step_is_exported() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.sc");
        std::fs::write(&source, b"x").unwrap();
        let mut c = connector_with_cli("C:/no/such/solidcraft-cli.exe");
        match c.export(&source, &dir.path().join("a.dxf"), "dxf") {
            Err(ConnectorError::Unsupported(Operation::Export, _)) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn a_missing_source_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = connector_with_cli("C:/no/such/solidcraft-cli.exe");
        match c.export(&dir.path().join("gone.sc"), &dir.path().join("gone.step"), "step") {
            Err(ConnectorError::Failed(why)) => assert!(why.contains("isn't there"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn a_cli_that_does_not_run_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.sc");
        std::fs::write(&source, b"x").unwrap();
        let mut c = connector_with_cli("C:/no/such/solidcraft-cli.exe");
        match c.export(&source, &dir.path().join("out").join("a.step"), "STEP") {
            Err(ConnectorError::Failed(why)) => {
                assert!(why.contains("could not list the bodies"), "{why}");
                assert!(why.contains("couldn't start"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!dir.path().join("out").join(".a.step.work").exists());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn export_bodies_takes_each_name_once_in_order() {
        let results = vec![json!({"bodies": [{"name": "Plate"}, {"name": "Plate (part:2)"}, {"name": "Plate"}, {"definition": "x"}]})];
        assert_eq!(export_bodies(&results).unwrap(), vec!["Plate".to_string(), "Plate (part:2)".to_string()]);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn export_bodies_refuses_an_empty_or_missing_list() {
        let why = export_bodies(&[json!({"bodies": []})]).unwrap_err();
        assert!(why.contains("no bodies"), "{why}");
        for results in [vec![json!({})], vec![]] {
            let why = export_bodies(&results).unwrap_err();
            assert!(why.contains("no body list"), "{why}");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_export_command_names_the_path_and_every_body() {
        let target = Path::new("out").join("a.step");
        let names = vec!["Plate".to_string(), "Plate (part:2)".to_string()];
        assert_eq!(
            export_command(&target, &names),
            json!({"command": "file.export_step", "params": {"path": target.display().to_string(), "bodies": ["Plate", "Plate (part:2)"], "persistent_face_names": true}})
        );
    }

    /// The installed `solidcraft-cli` writes the same STEP bytes twice, in millimetres. Only with
    /// `PDM_LIVE_SOLIDCRAFT=1`, and with `PDM_TEST_SPLIT_BODIES_1` naming a SolidCraft design with
    /// several bodies (the first split sample).
    #[test]
    #[allow(clippy::unwrap_used)]
    fn live_a_design_exports_to_step_in_millimetres() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(source) = std::env::var_os("PDM_TEST_SPLIT_BODIES_1").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SPLIT_BODIES_1 to a SolidCraft design with several bodies, the first split sample");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let mut c = SolidCraftConnector {
            info: ConnectorInfo { id: "solidcraft".into(), kind: "solidcraft".into(), extensions: vec!["sc".into()] },
            program: PathBuf::from("solidcraft"),
            control_dir: None,
            cli,
            rebuilt_bodies: RebuiltBodies::Warn,
            conn: None,
            subscribed: false,
            port: None,
            failed: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a").join("test-bodies.step");
        let second = dir.path().join("b").join("test-bodies.step");
        c.export(&source, &first, "step").unwrap();
        c.export(&source, &second, "step").unwrap();
        let text = std::fs::read_to_string(&first).unwrap();
        assert!(text.starts_with("ISO-10303-21;"), "{}", text.chars().take(80).collect::<String>());
        assert!(text.contains("SI_UNIT(.MILLI.,.METRE.)"));
        assert_eq!(std::fs::read(&first).unwrap(), std::fs::read(&second).unwrap());
    }

    /// A design that links one part two times, at x 0 and x 60, exports as one flat STEP file: no
    /// assembly usage, and both bodies where the design puts them. Only with `PDM_LIVE_SOLIDCRAFT=1`,
    /// and with `PDM_TEST_SC_PLACE_LINK_TWO` naming that design.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn live_a_linked_part_is_exported_flat_in_its_place() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(sample) = std::env::var_os("PDM_TEST_SC_PLACE_LINK_TWO").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_PLACE_LINK_TWO to a SolidCraft design that links one part two times, at x 0 and x 60");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let mut c = SolidCraftConnector {
            info: ConnectorInfo { id: "solidcraft".into(), kind: "solidcraft".into(), extensions: vec!["sc".into()] },
            program: PathBuf::from("solidcraft"),
            control_dir: None,
            cli: cli.clone(),
            rebuilt_bodies: RebuiltBodies::Warn,
            conn: None,
            subscribed: false,
            port: None,
            failed: None,
        };
        let dir = tempfile::tempdir().unwrap();
        // The pinned copy sits alone in its folder, so the export gets a folder with only the design.
        let alone = dir.path().join("in");
        std::fs::create_dir_all(&alone).unwrap();
        let source = alone.join(sample.file_name().unwrap());
        std::fs::copy(&sample, &source).unwrap();
        let step = dir.path().join("out").join("linker.step");
        c.export(&source, &step, "step").unwrap();

        let text = std::fs::read_to_string(&step).unwrap();
        assert!(text.starts_with("ISO-10303-21;"), "{}", text.chars().take(80).collect::<String>());
        assert!(!text.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE"), "the export is an assembly file");

        let eval_json = dir.path().join("eval.json");
        let status = Command::new(&cli).arg("eval").arg(&step).arg("--json-out").arg(&eval_json).arg("--quiet").status().unwrap();
        assert!(status.success(), "eval exit {status:?}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&eval_json).unwrap()).unwrap();
        let bodies = v["bodies"].as_array().unwrap();
        assert_eq!(bodies.len(), 2, "{v}");
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for body in bodies {
            let lo = body["bbox"]["min"].as_array().unwrap();
            let hi = body["bbox"]["max"].as_array().unwrap();
            for axis in 0..3 {
                min[axis] = min[axis].min(lo[axis].as_f64().unwrap());
                max[axis] = max[axis].max(hi[axis].as_f64().unwrap());
            }
        }
        for (axis, (want_min, want_max)) in [(0.0, 100.0), (0.0, 30.0), (0.0, 10.0)].into_iter().enumerate() {
            assert!((min[axis] - want_min).abs() <= 0.01, "min axis {axis}: {}", min[axis]);
            assert!((max[axis] - want_max).abs() <= 0.01, "max axis {axis}: {}", max[axis]);
        }
    }

    /// A design that SolidCraft rebuilds with another shape than the bodies saved in it. With the `refuse`
    /// setting the export makes no STEP file. With `warn` it goes on and writes one. Only with
    /// `PDM_LIVE_SOLIDCRAFT=1`, and with `PDM_TEST_SC_REBUILT_DESIGN` naming that design.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn live_a_rebuilt_design_gets_no_step_copy_with_refuse() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(source) = std::env::var_os("PDM_TEST_SC_REBUILT_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_REBUILT_DESIGN to a SolidCraft design that the installed solidcraft-cli rebuilds with another shape");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let connector = |rebuilt_bodies: RebuiltBodies| SolidCraftConnector {
            info: ConnectorInfo { id: "solidcraft".into(), kind: "solidcraft".into(), extensions: vec!["sc".into()] },
            program: PathBuf::from("solidcraft"),
            control_dir: None,
            cli: cli.clone(),
            rebuilt_bodies,
            conn: None,
            subscribed: false,
            port: None,
            failed: None,
        };
        let dir = tempfile::tempdir().unwrap();

        let refused = dir.path().join("refuse").join("rebuilt.step");
        let mut c = connector(RebuiltBodies::Refuse);
        let e = c.export(&source, &refused, "step").unwrap_err();
        let text = e.to_string();
        eprintln!("refused: {text}");
        assert!(text.contains("made no STEP copy"), "{text}");
        assert!(text.contains("SolidCraft said:"), "{text}");
        assert!(!refused.exists(), "a STEP file was written with refuse");

        let warned = dir.path().join("warn").join("rebuilt.step");
        let mut c = connector(RebuiltBodies::Warn);
        c.export(&source, &warned, "step").unwrap();
        let text = std::fs::read_to_string(&warned).unwrap();
        assert!(text.starts_with("ISO-10303-21;"), "{}", text.chars().take(80).collect::<String>());
    }
}
