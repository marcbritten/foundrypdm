//! Starting the always-running agent at sign-in (milestone M5, part 4): `login-start on | off |
//! status`.
//!
//! - **How:** a value in the per-user Run key (`HKCU\...\CurrentVersion\Run`), so the agent runs as
//!   the signed-in user, never as a service. The value starts
//!   `pdm-agent-login.exe` (beside this program), which starts `pdm-agent serve` with no console
//!   window.
//! - **The command stands alone:** both paths are absolute and quoted, and the configuration is
//!   named (a `PDM_AGENT_CONFIG` set in a shell isn't there at sign-in). `on` refuses a
//!   configuration the agent couldn't start with (no local root, no server).
//! - **Task Manager** can turn a Run entry off without removing it (`StartupApproved\Run`); `status`
//!   reads that flag and never writes it. On this PC the entries Windows starts carry `02` as the
//!   first byte; any other value is shown as "possibly turned off" with the byte, not guessed.
//! - None of these open the local root, so they work while the agent runs.

use crate::reg;
use crate::Failure;
use pdm_agent_core::config::AgentConfig;
use std::path::{Path, PathBuf};

pub const COMMANDS: [&str; 1] = ["login-start"];

/// The per-user Run key.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Task Manager keeps a Run entry turned on or off.
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The Run value's name (working name; the product name is [NEEDS CONFIRMATION]).
const VALUE_NAME: &str = "pdm-agent";
const LAUNCHER: &str = "pdm-agent-login.exe";
/// Windows runs at most this many characters of a Run entry's command [general: Microsoft's
/// documentation of the Run and RunOnce keys].
const MAX_COMMAND: usize = 260;

/// `login-start on | off | status`. `config` is the global `--config`.
pub fn run(args: &[String], config: Option<&Path>) -> Result<(), Failure> {
    match args {
        [what] if what == "on" => on(config),
        [what] if what == "off" => off(),
        [what] if what == "status" => status(),
        _ => Err(Failure::Usage),
    }
}

/// The Run entry's command: the launcher and the configuration, both absolute and quoted.
pub fn command_line(launcher: &Path, config: &Path) -> Result<String, String> {
    for p in [launcher, config] {
        if !p.is_absolute() {
            return Err(format!("{} isn't a full path", p.display()));
        }
        if p.to_string_lossy().contains('"') {
            return Err(format!("{} has a quote mark in it, which a Run entry can't hold", p.display()));
        }
    }
    let cmd = format!("\"{}\" --config \"{}\"", launcher.display(), config.display());
    if cmd.chars().count() > MAX_COMMAND {
        return Err(format!("the command would be {} characters; Windows runs at most {MAX_COMMAND} from a Run entry: use shorter paths", cmd.chars().count()));
    }
    Ok(cmd)
}

/// The launcher's path in a Run command: the first quoted part.
fn launcher_in(cmd: &str) -> Option<&str> {
    cmd.strip_prefix('"')?.split('"').next()
}

/// The configuration in a Run command: the quoted part after `--config`.
fn config_in(cmd: &str) -> Option<&str> {
    cmd.split_once("--config \"")?.1.split('"').next()
}

/// Whether `p` is in a Cargo build folder (`target\debug`, `target\release`).
pub fn in_build_folder(p: &Path) -> bool {
    let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
    parts.windows(2).any(|w| w[0] == "target" && (w[1] == "debug" || w[1] == "release"))
}

fn launcher_path() -> Result<PathBuf, Failure> {
    let me = std::env::current_exe().map_err(|e| Failure::Other(format!("can't find this program: {e}")))?;
    let launcher = me.parent().map(|d| d.join(LAUNCHER)).ok_or_else(|| Failure::Other("this program has no folder".into()))?;
    if launcher.is_file() {
        Ok(launcher)
    } else {
        Err(Failure::Other(format!("{} isn't there; it is built with pdm-agent", launcher.display())))
    }
}

/// The configuration the agent will start with at sign-in: named, absolute, and able to start
/// the agent (a local root and a server).
pub fn config_for_login(config: Option<&Path>) -> Result<PathBuf, Failure> {
    let given = config.map(Path::to_path_buf).or_else(|| std::env::var_os("PDM_AGENT_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from));
    let path = given.ok_or_else(|| {
        Failure::Other("starting at sign-in needs a configuration file: pass --config FILE (a variable set in a shell isn't there at sign-in)".into())
    })?;
    let path = std::path::absolute(&path).map_err(|e| Failure::Other(format!("{}: {e}", path.display())))?;
    let cfg = AgentConfig::load(&path).map_err(Failure::Config)?;
    if cfg.local_root.is_none() {
        return Err(Failure::Other(format!("{} has no local_root, so the agent couldn't start at sign-in", path.display())));
    }
    if cfg.server.is_none() {
        return Err(Failure::Other(format!("{} has no [server], so the agent couldn't start at sign-in", path.display())));
    }
    Ok(path)
}

/// Start the agent at sign-in: write the Run value. Returns the command written.
pub fn enable(config: Option<&Path>) -> Result<String, Failure> {
    let config = config_for_login(config)?;
    let launcher = launcher_path()?;
    let cmd = command_line(&launcher, &config).map_err(Failure::Other)?;
    reg::set_string(RUN_KEY, VALUE_NAME, &cmd).map_err(Failure::Other)?;
    Ok(cmd)
}

/// Stop the agent starting at sign-in: remove the Run value. `true` when it was there.
pub fn disable() -> Result<bool, Failure> {
    reg::delete_value(RUN_KEY, VALUE_NAME).map_err(Failure::Other)
}

/// Whether the agent starts at sign-in (the Run value is there).
pub fn is_on() -> bool {
    matches!(reg::get_string(RUN_KEY, VALUE_NAME), Ok(Some(_)))
}

fn on(config: Option<&Path>) -> Result<(), Failure> {
    let cmd = enable(config)?;
    println!("the PDM agent will start when you sign in to Windows:\n  {cmd}");
    if let Ok(launcher) = launcher_path()
        && in_build_folder(&launcher)
    {
        eprintln!(
            "warning: {} is in a build folder; while the agent runs it holds pdm-agent.exe, so building it again fails until `pdm-agent stop`",
            launcher.display()
        );
    }
    println!("`pdm-agent serve` starts it now; `pdm-agent login-start off` undoes this");
    Ok(())
}

fn off() -> Result<(), Failure> {
    if disable()? {
        println!("the PDM agent won't start at sign-in any more (a running agent keeps running; `pdm-agent stop` ends it)");
    } else {
        println!("the PDM agent wasn't set to start at sign-in");
    }
    Ok(())
}

/// What Task Manager's flag for an entry says.
pub fn approved_text(flag: Option<&[u8]>) -> String {
    match flag {
        None => "no flag (Windows starts it)".into(),
        Some([0x02, ..]) => "on".into(),
        Some([b, ..]) => format!("possibly turned off in Task Manager (flag {b:02X}; entries Windows starts on this PC have 02)"),
        Some([]) => "an empty flag".into(),
    }
}

fn status() -> Result<(), Failure> {
    let Some(cmd) = reg::get_string(RUN_KEY, VALUE_NAME).map_err(Failure::Other)? else {
        println!("start at sign-in: off");
        return Ok(());
    };
    println!("start at sign-in: on");
    println!("command:          {cmd}");
    let here = launcher_path().ok();
    match launcher_in(&cmd) {
        Some(l) if Path::new(l).is_file() => {
            let same = here.as_deref().is_some_and(|h| pdm_agent_core::paths::same_file(h, Path::new(l)));
            println!("launcher:         there{}", if same { " (this install)" } else { " (another install than this one)" });
        }
        Some(l) => println!("launcher:         MISSING: {l}"),
        None => println!("launcher:         the command doesn't start with a quoted program"),
    }
    match config_in(&cmd) {
        Some(c) if Path::new(c).is_file() => println!("configuration:    there"),
        Some(c) => println!("configuration:    MISSING: {c}"),
        None => println!("configuration:    none named"),
    }
    let flag = reg::get_binary(APPROVED_KEY, VALUE_NAME).map_err(Failure::Other)?;
    println!("Task Manager:     {}", approved_text(flag.as_deref()));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[cfg(windows)] // Windows paths and the Windows-only agent pipe
    #[test]
    fn the_command_is_quoted_absolute_and_short_enough() {
        let cmd = command_line(Path::new(r"C:\Program Files\PDM\pdm-agent-login.exe"), Path::new(r"C:\PDM\agent.toml")).unwrap();
        assert_eq!(cmd, r#""C:\Program Files\PDM\pdm-agent-login.exe" --config "C:\PDM\agent.toml""#);
        assert_eq!(launcher_in(&cmd), Some(r"C:\Program Files\PDM\pdm-agent-login.exe"));
        assert_eq!(config_in(&cmd), Some(r"C:\PDM\agent.toml"));
        if cfg!(windows) {
            assert!(command_line(Path::new("pdm-agent-login.exe"), Path::new(r"C:\PDM\agent.toml")).unwrap_err().contains("full path"));
            assert!(command_line(Path::new(r"C:\a\pdm-agent-login.exe"), Path::new(r#"C:\a"b\agent.toml"#)).unwrap_err().contains("quote"));
            let long = format!(r"C:\{}\agent.toml", "x".repeat(240));
            assert!(command_line(Path::new(r"C:\a\pdm-agent-login.exe"), Path::new(&long)).unwrap_err().contains("at most 260"));
        }
    }

    #[cfg(windows)] // Windows paths and the Windows-only agent pipe
    #[test]
    fn build_folders_and_task_manager_flags() {
        assert!(in_build_folder(Path::new(r"C:\src\pdm-agent\target\debug\pdm-agent-login.exe")));
        assert!(in_build_folder(Path::new(r"C:\src\pdm-agent\Target\Release\pdm-agent-login.exe")));
        assert!(!in_build_folder(Path::new(r"C:\Program Files\PDM\pdm-agent-login.exe")));
        assert_eq!(approved_text(Some(&[2, 0, 0, 0])), "on");
        assert!(approved_text(Some(&[3, 0, 0, 0])).contains("possibly turned off") && approved_text(Some(&[3])).contains("flag 03"));
        assert!(approved_text(None).contains("Windows starts it"));
    }

    #[cfg(windows)] // Windows paths and the Windows-only agent pipe
    #[test]
    fn a_configuration_that_couldnt_start_the_agent_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("agent.toml");
        std::fs::write(&f, "local_root = \"C:/PDM\"\n").unwrap();
        let e = config_for_login(Some(&f)).err().unwrap();
        assert!(matches!(&e, Failure::Other(m) if m.contains("no [server]")));
        std::fs::write(&f, "[server]\nurl = \"https://pdm.example\"\n").unwrap();
        assert!(matches!(config_for_login(Some(&f)).err().unwrap(), Failure::Other(m) if m.contains("no local_root")));
        std::fs::write(&f, "local_root = \"C:/PDM\"\n[server]\nurl = \"https://pdm.example\"\n").unwrap();
        assert!(matches!(config_for_login(Some(&f)), Ok(p) if p == f));
    }

    /// The registry calls, on a throwaway key under `HKCU\Software\pdm-agent-tests` (never the
    /// Run key): write, read, remove, and the key removed after.
    #[cfg(windows)]
    #[test]
    fn values_are_written_read_and_removed_on_a_test_key() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let key = format!(r"Software\pdm-agent-tests\{}-{nanos}", std::process::id());
        assert_eq!(reg::get_string(&key, VALUE_NAME).unwrap(), None, "a key that isn't there reads as no value");
        let cmd = r#""C:\Program Files\PDM\pdm-agent-login.exe" --config "C:\PDM\agent.toml""#;
        reg::set_string(&key, VALUE_NAME, cmd).unwrap();
        assert_eq!(reg::get_string(&key, VALUE_NAME).unwrap().as_deref(), Some(cmd));
        assert_eq!(reg::get_binary(&key, "missing").unwrap(), None);
        assert!(reg::delete_value(&key, VALUE_NAME).unwrap());
        assert!(!reg::delete_value(&key, VALUE_NAME).unwrap(), "already gone");
        reg::delete_test_key(&key).unwrap();
        assert!(reg::delete_test_key(r"Software\pdm-agent-tests\").is_err() && reg::delete_test_key(RUN_KEY).is_err());
    }
}
