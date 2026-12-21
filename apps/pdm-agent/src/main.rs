//! The local PDM agent. For now: manual checks of the connectors and the watcher.
//!
//! ```text
//! pdm-agent [--config FILE] connectors        each connector: status, file types, operations
//! pdm-agent [--config FILE] watch <folder> [--seconds N]
//!                                             saves and lock changes for every connector's types
//! pdm-agent [--config FILE] open <file> [--read-only]
//!                                             open a file with the connector for its type
//! pdm-agent [--config FILE] check-config      read and check the configuration only
//! pdm-agent channel-status                    SolidCraft's control channel: on, and answering?
//! pdm-agent follow [--seconds N]              print SolidCraft's channel events (default 30 s)
//! pdm-agent hash <file>                       SHA-256 and length of a file
//! pdm-agent call <method> [<json params>]     one SolidCraft channel request (only in a build with the
//!                                             dev-commands feature: it can change the open design)
//!
//! PDM commands, against the PDM server (the configuration's [server]) or a development server in a folder:
//! pdm-agent [--config FILE] [--root DIR] [--dev-server DIR]
//!     add <file> | checkout <file> | checkin <file> [--keep] [--saved] [--other-design]
//!     | undo-checkout <file> [--discard] | take-over <file> | get <file> | properties <file> | status | items
//!     | mcp                                 serve the PDM's MCP tools on stdio
//!     | cam-push <piece> [--connector ID]   pin the checked-in version, build its CAM job
//!     | cam-jobs | cam-refresh <piece>      list jobs; bring a piece's jobs to its current version
//!     | cam-status <job> | cam-post <job> --out FILE
//!     | cam-programs [<job>]               posted programs this account may see (the floor:
//!                                          released ones), and the copies pulled to this PC
//!     | cam-pull <record> [--out FILE] [--replace]
//!                                          pull a released program (into floor_dir), read-only. A router program also brings its setup sheet.
//!     | split <design>                     split a design's checked-in version into part DXF items
//!     | import <folder> [--dry-run] [--report <file>] [--design-writes on|off]
//!                                          plan the import of a folder, write a report, change nothing
//!
//! Add and checkin also send the files a design links as the version's references, and add the linked files that are not in the PDM yet.
//!
//! The always-running agent (one per Windows user; MCP clients reach it through `mcp`):
//! pdm-agent [--config FILE] [--root DIR] [--dev-server DIR] serve [--renew-secs N] [--no-tray]
//!                                                      run until `stop`; renews check-outs hourly,
//!                                                      checks the server, watches the local root;
//!                                                      a tray icon and status window unless --no-tray
//! pdm-agent stop | agent-status                        end it; show its state
//! pdm-agent action <name> [<file>]   one user action through the running agent (the tray and the Explorer menu use it)
//! pdm-agent --config FILE login-start on | off | status
//!                                                      start it at sign-in (the per-user Run key,
//!                                                      through pdm-agent-login.exe: no console window)
//! pdm-agent mcp                                        the MCP bridge to it, on stdio
//! pdm-agent [--config FILE] [--root DIR] [--dev-server DIR] mcp --in-process
//!                                                      serve the MCP tools in this process instead
//!                                                      (development; it holds the local root)
//! pdm-agent [--config FILE] [--root DIR] shell-menu on | off | status
//!                                                      the PDM submenu in Explorer for files in the local root (written at each agent start with the tray)
//!
//! Signing in to the PDM server (the token is kept in the Windows Credential Manager):
//! pdm-agent [--config FILE] sign-in [--no-browser]     approve a code in the portal; keep the token
//! pdm-agent [--config FILE] sign-out                   revoke the token and remove it
//! pdm-agent [--config FILE] whoami                     who this computer is signed in as
//!
//! MCP connectors (set-up and development):
//! pdm-agent [--config FILE] mcp-tools <connector>      the server's tool list
//! pdm-agent [--config FILE] mcp-call <connector> <tool> [<json arguments>]
//!                                                      call one tool and print the result
//! ```
//!
//! The agent asks the user in a dialog before any MCP tool that changes something (the always-running
//! agent's comes from its tray window, and counts as No after 5 minutes). With
//! `PDM_AGENT_APPROVAL=deny` it refuses them all instead; nothing allows them all. The agent's
//! pipe, token file and log are in `%LOCALAPPDATA%\pdm-agent` on Windows, `~/.local/share/pdm-agent`
//! elsewhere, or `PDM_AGENT_DATA_DIR`.
//!
//! With no `--config`, the agent reads `PDM_AGENT_CONFIG` if set, else uses SolidCraft only.
//! `--root` overrides the configuration's `local_root`. A `<file>` is a local path or a project
//! path (`Project A/Bracket.sc`).
//! Exit codes: 0 done, 1 failed, 2 bad arguments or configuration, 3 SolidCraft's channel is off.

use pdm_agent_core::config::{AgentConfig, ConfigError, ConnectorKind};
use pdm_agent_core::connector::{Connector, ConnectorStatus, Operation};
use pdm_agent_core::export::ExportConnector;
use pdm_agent_core::files::FilesConnector;
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::lock::{LockState, now_secs};
use pdm_agent_mcp_connector::McpConnector;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::watch::{FolderEvent, SaveWatcher};
use pdm_agent_solidcraft::channel::{self, ChannelError, Connection};
use pdm_agent_camcraft::connector::CamCraftConnector;
use pdm_agent_solidcraft::connector::SolidCraftConnector;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

mod actions;
mod activity;
mod cam_queue;
mod capabilities;
mod daemon;
mod folder_setup;
mod import;
mod login;
mod mcp_server;
mod monitor;
mod pdm;
mod pipe;
mod reg;
mod menu_dll;
mod shell_menu;
mod signin;
mod tray;
// Off Windows only `register` is used, because the tray is Windows only.
#[cfg_attr(not(windows), allow(dead_code))]
mod toast;
// Off Windows only `status_text` is used. The menu, tooltip and icon parts are for the tray.
#[cfg_attr(not(windows), allow(dead_code))]
mod view;
#[cfg(test)] mod e2e_sheet_jobs;

const USAGE: &str = "usage: pdm-agent [--config FILE] connectors | watch <folder> [--seconds N] | open <file> [--read-only] | check-config
       pdm-agent channel-status | follow [--seconds N] | hash <file>
       pdm-agent [--config FILE] [--root DIR] [--dev-server DIR] add <file> | checkout <file> | checkin <file> [--keep] [--saved] [--other-design]
           | undo-checkout <file> [--discard] | take-over <file> | get <file> | properties <file> | status | items | mcp --in-process | serve [--renew-secs N] [--no-tray]
           | cam-push <piece> [--connector ID] | cam-jobs | cam-refresh <piece> | cam-status <job> | cam-post <job> --out FILE
           | cam-programs [<job>] | cam-pull <record> [--out FILE] [--replace]
           | split <design>
           | import <folder> [--dry-run] [--report <file>] [--design-writes on|off]   import the files of a folder (default: no writes into the designs)
       pdm-agent mcp | stop | agent-status | --config FILE login-start on | login-start off | login-start status
       pdm-agent action <name> [<file>] [--wait-secs N]
       pdm-agent [--config FILE] [--root DIR] shell-menu on | off | status
       pdm-agent [--config FILE] sign-in [--no-browser] | sign-out | whoami
       pdm-agent [--config FILE] mcp-tools <connector> | mcp-call <connector> <tool> [<json arguments>]";
#[cfg(feature = "dev-commands")]
const DEV_USAGE: &str = "\n       pdm-agent call <method> [<json params>]";
#[cfg(not(feature = "dev-commands"))]
const DEV_USAGE: &str = "";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let (config_path, root, dev_server) =
        match (take_option(&mut args, "--config"), take_option(&mut args, "--root"), take_option(&mut args, "--dev-server")) {
            (Ok(c), Ok(r), Ok(d)) => (
                c.map(PathBuf::from).or_else(|| std::env::var_os("PDM_AGENT_CONFIG").map(PathBuf::from)),
                r.map(PathBuf::from),
                d.map(PathBuf::from),
            ),
            _ => return usage(),
        };
    let result = match args.first().map(String::as_str) {
        Some("mcp") if args.len() == 1 => endpoint().and_then(|ep| daemon::bridge(&ep)),
        Some("mcp") if args.len() == 2 && args[1] == "--in-process" => {
            load(config_path.as_deref()).and_then(|c| pdm::run(c, root, dev_server, vec!["mcp".into()]))
        }
        Some("mcp") => Err(Failure::Usage),
        Some("serve") => {
            let served = load(config_path.as_deref()).and_then(|c| serve(c, root, dev_server, &args[1..], config_path.as_deref()));
            // Started at sign-in, nobody sees this console: the reason goes in the log too.
            if let (Err(e), Ok(ep)) = (&served, endpoint()) {
                daemon::note_in_log(&ep, &format!("the agent couldn't start: {}", failure_text(e)));
            }
            served
        }
        Some(cmd) if login::COMMANDS.contains(&cmd) => login::run(&args[1..], config_path.as_deref()),
        Some(cmd) if shell_menu::COMMANDS.contains(&cmd) => {
            load(config_path.as_deref()).and_then(|c| shell_menu::run(&args[1..], config_path.as_deref(), &c, root.clone()))
        }
        Some("action") => return action_cli(&args[1..]),
        Some("stop") if args.len() == 1 => stop(),
        Some("agent-status") if args.len() == 1 => agent_status(),
        Some(cmd) if pdm::COMMANDS.contains(&cmd) => load(config_path.as_deref()).and_then(|c| pdm::run(c, root, dev_server, args.clone())),
        Some(cmd) if signin::COMMANDS.contains(&cmd) => load(config_path.as_deref()).and_then(|c| signin::run(&c, &args)),
        Some("connectors") if args.len() == 1 => load(config_path.as_deref()).and_then(connectors),
        Some("check-config") if args.len() == 1 => load(config_path.as_deref()).map(|c| println!("ok: {} connector(s)", c.connectors.len())),
        Some("watch") => match args.get(1) {
            Some(folder) => {
                let folder = PathBuf::from(folder);
                seconds(&args[2..], 60).and_then(|s| load(config_path.as_deref()).and_then(|c| watch(c, folder, s)))
            }
            None => Err(Failure::Usage),
        },
        Some("open") => match (args.get(1), args.get(2).map(String::as_str), args.len()) {
            (Some(file), None, 2) => load(config_path.as_deref()).and_then(|c| open(c, Path::new(file), false)),
            (Some(file), Some("--read-only"), 3) => load(config_path.as_deref()).and_then(|c| open(c, Path::new(file), true)),
            _ => Err(Failure::Usage),
        },
        Some("channel-status") if args.len() == 1 => channel_status(),
        Some("follow") => seconds(&args[1..], 30).and_then(follow),
        Some("hash") if args.len() == 2 => hash(PathBuf::from(&args[1])),
        Some("mcp-tools") if args.len() == 2 => load(config_path.as_deref()).and_then(|c| mcp_tools(&c, &args[1])),
        Some("mcp-call") if (3..=4).contains(&args.len()) => {
            load(config_path.as_deref()).and_then(|c| mcp_call(&c, &args[1], &args[2], args.get(3).map(String::as_str)))
        }
        #[cfg(feature = "dev-commands")]
        Some("call") => match (args.get(1), args.get(2)) {
            (Some(method), params) if args.len() <= 3 => call(method, params.map(String::as_str)),
            _ => Err(Failure::Usage),
        },
        _ => Err(Failure::Usage),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage) => usage(),
        Err(Failure::Config(e)) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
        Err(Failure::ChannelOff(e)) => {
            eprintln!("{e}");
            ExitCode::from(3)
        }
        Err(Failure::Other(e)) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
        Err(Failure::Exit(code)) => ExitCode::from(code),
    }
}

fn failure_text(f: &Failure) -> String {
    match f {
        Failure::Usage => "bad arguments".into(),
        Failure::Config(e) => e.to_string(),
        Failure::ChannelOff(e) => e.to_string(),
        Failure::Other(e) => e.clone(),
        Failure::Exit(code) => format!("exit {code}"),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}{DEV_USAGE}");
    ExitCode::from(2)
}

enum Failure {
    Usage,
    Config(ConfigError),
    ChannelOff(ChannelError),
    Other(String),
    /// The command ran and its result is this exit code. Nothing more is printed.
    Exit(u8),
}

impl From<ChannelError> for Failure {
    fn from(e: ChannelError) -> Self {
        match e {
            ChannelError::NotRunning(_) | ChannelError::NoToken(_) => Failure::ChannelOff(e),
            other => Failure::Other(other.to_string()),
        }
    }
}

/// This user's agent endpoint.
fn endpoint() -> Result<pipe::Endpoint, Failure> {
    pipe::Endpoint::from_env().map_err(|e| Failure::Other(format!("the PDM agent's data folder: {e}")))
}

/// `serve [--renew-secs N] [--no-tray]`: run the always-running agent until `stop`.
fn serve(config: AgentConfig, root: Option<PathBuf>, dev_server: Option<PathBuf>, rest: &[String], config_path: Option<&Path>) -> Result<(), Failure> {
    use crate::mcp_server::{Approver, DenyAll, Dialog};
    let mut rest = rest.to_vec();
    let no_tray = match rest.iter().position(|a| a == "--no-tray") {
        Some(i) => {
            rest.remove(i);
            true
        }
        None => false,
    };
    let renew_every = match rest.as_slice() {
        [] => pdm_agent_core::workspace::RENEW_EVERY,
        [flag, n] if flag == "--renew-secs" => Duration::from_secs(n.parse::<u64>().map_err(|_| Failure::Usage)?.max(1)),
        _ => return Err(Failure::Usage),
    };
    let root = root
        .or_else(|| config.local_root.clone())
        .ok_or_else(|| Failure::Other("no local root: set local_root in the configuration, or pass --root DIR".into()))?;
    let source = match dev_server {
        Some(dir) => daemon::Source::Dev(dir),
        None => {
            let sc = signin::server_config(&config)?;
            daemon::Source::Http { url: sc.url.clone(), timeout: signin::timeout(sc) }
        }
    };
    let deny = std::env::var("PDM_AGENT_APPROVAL").as_deref() == Ok("deny");
    let ep = endpoint()?;
    // Found before the tray starts, so a second start shows no second icon.
    if let Ok(status) = daemon::control(&ep, "status") {
        println!("the PDM agent is already running (process {}, {})", status["pid"], status["state"].as_str().unwrap_or("?"));
        return Ok(());
    }
    let tray = if no_tray {
        None
    } else {
        // A person is at this PC: make their PDM folder easy to find, once (folder_setup).
        match folder_setup::ensure(&root, &ep.data_dir) {
            folder_setup::Outcome::Done(what) => daemon::note_in_log(&ep, &format!("PDM folder set up: {what}")),
            folder_setup::Outcome::Failed(why) => {
                eprintln!("warning: {why}");
                daemon::note_in_log(&ep, &format!("PDM folder not set up: {why}"));
            }
            folder_setup::Outcome::AlreadyDone => {}
        }
        // The Explorer menu is written with the tray, so its paths stay current (shell_menu).
        let abs_config = config_path.and_then(|p| std::path::absolute(p).ok());
        match shell_menu::at_start(&ep.data_dir, &root, abs_config.as_deref(), &config) {
            shell_menu::Outcome::Written(what) => daemon::note_in_log(&ep, &format!("Explorer menu written: {what}")),
            shell_menu::Outcome::Failed(why) => {
                eprintln!("warning: {why}");
                daemon::note_in_log(&ep, &format!("Explorer menu not written: {why}"));
            }
            shell_menu::Outcome::Off => {}
        }
        // Toasts need the agent's app id in the registry (toast).
        match toast::register() {
            Ok(what) => daemon::note_in_log(&ep, &format!("Notification app id written: {what}")),
            Err(why) => {
                eprintln!("warning: {why}");
                daemon::note_in_log(&ep, &format!("Notification app id not written: {why}"));
            }
        }
        let (portal, sign_in) = match &source {
            daemon::Source::Http { url, timeout } => (
                Some(url.trim_end_matches('/').to_string()),
                Some(tray::SignIn { url: url.clone(), timeout: *timeout }),
            ),
            daemon::Source::Dev(_) => (None, None),
        };
        let setup = tray::TraySetup {
            root: root.clone(),
            floor: config.floor_dir.is_some(),
            portal,
            sign_in,
            config: abs_config,
        };
        match tray::Tray::start(ep.clone(), setup, tray::PROMPT_TIMEOUT) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("warning: no tray icon ({e}); `pdm-agent agent-status` shows the state");
                None
            }
        }
    };
    let approver: Box<dyn Fn() -> Box<dyn Approver> + Send> = match (&tray, deny) {
        (_, true) => Box::new(|| -> Box<dyn Approver> { Box::new(DenyAll) }),
        (Some(t), false) => {
            let asks = t.approver();
            Box::new(move || -> Box<dyn Approver> { Box::new(asks.clone()) })
        }
        (None, false) => Box::new(|| -> Box<dyn Approver> { Box::new(Dialog) }),
    };
    let panel = if config.solidcraft_panel {
        pdm_agent_solidcraft::panel::settings_dir().map(|d| daemon::PanelWatch {
            file: pdm_agent_solidcraft::panel::requests_file(&d),
            show: pdm_agent_solidcraft::panel::show_in_solidcraft,
        })
    } else {
        None
    };
    let opts = daemon::Options {
        config,
        root,
        source,
        renew_every,
        tick: renew_every.min(Duration::from_secs(30)),
        store: signin::token_store()?,
        approver,
        panel,
    };
    let served = daemon::serve(&ep, opts);
    // The window goes with the agent (its icon too).
    drop(tray);
    match served? {
        Some(daemon::Started::AlreadyRunning(status)) => {
            println!("the PDM agent is already running (process {}, {})", status["pid"], status["state"].as_str().unwrap_or("?"));
        }
        None => println!("the PDM agent stopped"),
    }
    Ok(())
}

/// `stop`: ask the running agent to stop after its current request, and wait a little for it.
fn stop() -> Result<(), Failure> {
    let ep = endpoint()?;
    daemon::control(&ep, "stop").map_err(Failure::Other)?;
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if matches!(pipe::connect(&ep, Duration::from_millis(200)), Err(pipe::ConnectError::NotRunning)) {
            println!("the PDM agent stopped");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("the PDM agent will stop when its current request is done (an Allow prompt may be open)");
    Ok(())
}

/// `action <name> [<file>] [--wait-secs N]`: one user action through the running agent. Always
/// prints one line of JSON: the agent's answer, or why it could not be asked. Exit 0 when done,
/// 4 when no agent is running, 1 when the action failed or could not be asked.
fn action_cli(rest: &[String]) -> ExitCode {
    let mut rest = rest.to_vec();
    let wait_secs = match take_option(&mut rest, "--wait-secs") {
        Ok(None) => 600,
        Ok(Some(n)) => match n.parse::<u64>() {
            Ok(n) => n,
            Err(_) => return usage(),
        },
        Err(()) => return usage(),
    };
    let (name, path) = match rest.as_slice() {
        [name] => (name.as_str(), None),
        [name, file] => (name.as_str(), Some(file.as_str())),
        _ => return usage(),
    };
    let ep = match endpoint() {
        Ok(ep) => ep,
        Err(f) => return action_cannot_reach(&failure_text(&f)),
    };
    match daemon::action(&ep, name, path, Duration::from_secs(wait_secs)) {
        Ok(answer) => {
            println!("{answer}");
            if answer["ok"] == true { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(daemon::ActionError::NotRunning) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "not_running": true,
                    "title": "The PDM agent is not running",
                    "text": "The PDM agent is not running on this computer, so it cannot do this action.",
                })
            );
            ExitCode::from(4)
        }
        Err(daemon::ActionError::Failed(e)) => action_cannot_reach(&e),
    }
}

/// The one-line answer of `action` when the agent could not be asked.
fn action_cannot_reach(why: &str) -> ExitCode {
    println!("{}", serde_json::json!({"ok": false, "title": "The PDM menu cannot reach the agent", "text": why}));
    ExitCode::FAILURE
}

/// `agent-status`: the running agent's state, and the last server capabilities kept for its
/// server (at its start or at a sign-in). Fails when it isn't running.
fn agent_status() -> Result<(), Failure> {
    let ep = endpoint()?;
    let s = daemon::control(&ep, "status").map_err(Failure::Other)?;
    print!("{}", view::status_text(&s));
    if let Some(line) = s["server"].as_str().and_then(|url| capabilities::kept_line(&ep.data_dir, url)) {
        println!("{line}");
    }
    Ok(())
}

/// Remove `--name VALUE` from `args`. `Err` when the value is missing.
fn take_option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, ()> {
    let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
    if i + 1 >= args.len() {
        return Err(());
    }
    let value = args.remove(i + 1);
    args.remove(i);
    Ok(Some(value))
}

fn seconds(rest: &[String], default: u64) -> Result<u64, Failure> {
    match rest {
        [] => Ok(default),
        [flag, n] if flag == "--seconds" => n.parse().map_err(|_| Failure::Usage),
        _ => Err(Failure::Usage),
    }
}

fn load(path: Option<&Path>) -> Result<AgentConfig, Failure> {
    match path {
        Some(p) => AgentConfig::load(p).map_err(Failure::Config),
        None => Ok(AgentConfig::default_config()),
    }
}

/// One connector for each enabled `[[connector]]`.
fn registry(config: &AgentConfig) -> Registry {
    let connectors = config
        .enabled()
        .map(|c| -> Box<dyn Connector> {
            match c.kind {
                ConnectorKind::Solidcraft => Box::new(SolidCraftConnector::from_config(c)),
                ConnectorKind::Files => Box::new(FilesConnector::from_config(c)),
                ConnectorKind::Export => Box::new(ExportConnector::from_config(c)),
                ConnectorKind::Mcp => Box::new(McpConnector::from_config(c)),
                ConnectorKind::Camcraft => Box::new(CamCraftConnector::from_config(c)),
            }
        })
        .collect();
    Registry::new(connectors)
}

fn connectors(config: AgentConfig) -> Result<(), Failure> {
    let mut r = registry(&config);
    for c in r.iter_mut() {
        let info = c.info().clone();
        let status = match c.status() {
            ConnectorStatus::Ready => "ready".to_string(),
            ConnectorStatus::Limited(why) => format!("limited: {why}"),
            ConnectorStatus::Off(why) => format!("off: {why}"),
        };
        let ops: Vec<&str> = c.operations().into_iter().map(Operation::name).collect();
        let exts: Vec<String> = info.extensions.iter().map(|e| format!(".{e}")).collect();
        println!("{} ({})", info.id, info.kind);
        println!("  files:      {}", if exts.is_empty() { "-".into() } else { exts.join(" ") });
        println!("  status:     {status}");
        println!("  operations: {}", if ops.is_empty() { "-".into() } else { ops.join(", ") });
        println!("  lock files: {}", if c.lock_convention().is_some() { "yes" } else { "no" });
    }
    Ok(())
}

fn watch(config: AgentConfig, folder: PathBuf, secs: u64) -> Result<(), Failure> {
    let r = registry(&config);
    let options = r.watch_options(Duration::from_millis(750));
    println!("watching {} for {secs} s: {}", folder.display(), options.extensions.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" "));
    let mut w = SaveWatcher::new(&folder, options).map_err(|e| Failure::Other(e.to_string()))?;
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let left = end.saturating_duration_since(Instant::now());
        for event in w.poll(left.min(Duration::from_secs(1))) {
            match event {
                FolderEvent::Saved { path, sha256, len } => println!("saved   {} ({len} bytes, {})", path.display(), &sha256[..12]),
                FolderEvent::Removed { path } => println!("removed {}", path.display()),
                FolderEvent::LockChanged { document, state: LockState::Held(l) } => {
                    let state = if l.is_stale(now_secs()) { "stale lock" } else { "open" };
                    println!("{state:<7} {} (by {} on {}, {})", document.display(), l.user, l.host, l.app);
                }
                FolderEvent::LockChanged { document, state: LockState::Unreadable(why) } => {
                    println!("open    {} (a lock that doesn't read: {why})", document.display())
                }
                FolderEvent::LockChanged { document, state: LockState::Absent } => println!("closed  {}", document.display()),
                FolderEvent::SidecarChanged { export } => println!("sidecar {}", export.display()),
                FolderEvent::Error(e) => eprintln!("watch error: {e}"),
            }
        }
    }
    Ok(())
}

fn open(config: AgentConfig, file: &Path, read_only: bool) -> Result<(), Failure> {
    let mut r = registry(&config);
    let Some(c) = r.for_path(file) else {
        return Err(Failure::Other(format!("no connector handles {}", file.display())));
    };
    let id = c.info().id.clone();
    c.open(file, read_only).map_err(|e| Failure::Other(format!("{id}: {e}")))?;
    println!("opened with {id}{}", if read_only { ", read-only" } else { "" });
    Ok(())
}

/// Only reads `document.revision`: an opaque id and a number. No design names or paths.
fn channel_status() -> Result<(), Failure> {
    let endpoint = channel::discover()?;
    println!("port: {}", endpoint.port);
    match &endpoint.token_file {
        Some(f) => println!("token file: {}", f.display()),
        None => println!("token: from SOLIDCRAFT_CONTROL_TOKEN"),
    }
    let mut c = Connection::connect(&endpoint)?;
    let started = Instant::now();
    let rev = c.revision()?;
    println!("answers: yes ({} ms)", started.elapsed().as_millis());
    println!("active design: id {}, revision {}", rev.document_id, rev.revision);
    Ok(())
}

fn follow(secs: u64) -> Result<(), Failure> {
    let endpoint = channel::discover()?;
    let mut c = Connection::connect(&endpoint)?;
    let rev = c.subscribe()?;
    println!("subscribed: id {}, revision {}", rev.document_id, rev.revision);
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let left = end.saturating_duration_since(Instant::now());
        if let Some(event) = c.next_event(left.min(Duration::from_secs(1)))? {
            println!("{event:?}");
        }
    }
    Ok(())
}

#[cfg(feature = "dev-commands")]
fn call(method: &str, params: Option<&str>) -> Result<(), Failure> {
    let params = match params {
        Some(text) => serde_json::from_str(text).map_err(|e| Failure::Other(format!("params aren't JSON: {e}")))?,
        None => serde_json::json!({}),
    };
    let endpoint = channel::discover()?;
    let mut c = Connection::connect(&endpoint)?;
    let result = c.call(method, params)?;
    println!("{}", serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string()));
    Ok(())
}

fn hash(file: PathBuf) -> Result<(), Failure> {
    let (digest, len) = sha256_file(&file).map_err(|e| Failure::Other(format!("{}: {e}", file.display())))?;
    println!("{digest}  {len}  {}", file.display());
    Ok(())
}

/// A configured MCP connector by id, enabled or not (a disabled one can be set up first).
fn mcp_connector(config: &AgentConfig, id: &str) -> Result<McpConnector, Failure> {
    let c = config.connectors.iter().find(|c| c.id == id).ok_or_else(|| Failure::Other(format!("no connector `{id}` in the configuration")))?;
    if c.kind != ConnectorKind::Mcp {
        return Err(Failure::Other(format!("connector `{id}` is a {} connector, not mcp", c.kind.name())));
    }
    Ok(McpConnector::from_config(c))
}

/// The tools an MCP connector's server offers: what a mapping can name.
fn mcp_tools(config: &AgentConfig, id: &str) -> Result<(), Failure> {
    let mut m = mcp_connector(config, id)?;
    let tools = m.tool_list().map_err(Failure::Other)?;
    for t in &tools {
        let mut line = t.description.lines().next().unwrap_or_default().to_string();
        if line.chars().count() > 100 {
            line = line.chars().take(97).collect::<String>() + "...";
        }
        println!("{:<32} {line}", t.name);
    }
    println!("{} tool(s)", tools.len());
    Ok(())
}

/// Call one tool on an MCP connector's server and print the result.
fn mcp_call(config: &AgentConfig, id: &str, tool: &str, args: Option<&str>) -> Result<(), Failure> {
    let args = match args {
        Some(text) => serde_json::from_str(text).map_err(|e| Failure::Other(format!("arguments aren't JSON: {e}")))?,
        None => serde_json::json!({}),
    };
    let mut m = mcp_connector(config, id)?;
    let r = m.call_tool(tool, args).map_err(Failure::Other)?;
    let v = r.value();
    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()));
    if r.is_error {
        return Err(Failure::Other(format!("{tool} answered with an error")));
    }
    Ok(())
}
