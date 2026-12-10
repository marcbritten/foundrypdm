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
//! - **Linux:** a systemd user unit, `pdm-agent.service`, in `~/.config/systemd/user` (or
//!   `$XDG_CONFIG_HOME`). It runs `pdm-agent serve --config FILE`. Logins need `loginctl
//!   enable-linger` to keep it running with no sign-in.
//! - None of these open the local root, so they work while the agent runs.

#[cfg(not(target_os = "linux"))]
use crate::reg;
use crate::Failure;
use pdm_agent_core::config::AgentConfig;
use std::path::{Path, PathBuf};

pub const COMMANDS: [&str; 1] = ["login-start"];

/// The per-user Run key.
#[cfg_attr(target_os = "linux", allow(dead_code))]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Task Manager keeps a Run entry turned on or off.
#[cfg_attr(target_os = "linux", allow(dead_code))]
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The Run value's name (working name; the product name is [NEEDS CONFIRMATION]).
#[cfg_attr(target_os = "linux", allow(dead_code))]
const VALUE_NAME: &str = "pdm-agent";
#[cfg_attr(target_os = "linux", allow(dead_code))]
const LAUNCHER: &str = "pdm-agent-login.exe";
/// Windows runs at most this many characters of a Run entry's command [general: Microsoft's
/// documentation of the Run and RunOnce keys].
#[cfg_attr(target_os = "linux", allow(dead_code))]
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
#[cfg_attr(target_os = "linux", allow(dead_code))]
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
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn launcher_in(cmd: &str) -> Option<&str> {
    cmd.strip_prefix('"')?.split('"').next()
}

/// The configuration in a Run command: the quoted part after `--config`.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn config_in(cmd: &str) -> Option<&str> {
    cmd.split_once("--config \"")?.1.split('"').next()
}

/// Whether `p` is in a Cargo build folder (`target\debug`, `target\release`).
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn in_build_folder(p: &Path) -> bool {
    let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
    parts.windows(2).any(|w| w[0] == "target" && (w[1] == "debug" || w[1] == "release"))
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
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

/// Start the agent at sign-in: write the Run value (Windows) or the systemd unit (Linux). Returns the command written.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn enable(config: Option<&Path>) -> Result<String, Failure> {
    #[cfg(target_os = "linux")]
    {
        systemd::enable(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let config = config_for_login(config)?;
        let launcher = launcher_path()?;
        let cmd = command_line(&launcher, &config).map_err(Failure::Other)?;
        reg::set_string(RUN_KEY, VALUE_NAME, &cmd).map_err(Failure::Other)?;
        Ok(cmd)
    }
}

/// Stop the agent starting at sign-in: remove the Run value. `true` when it was there.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn disable() -> Result<bool, Failure> {
    #[cfg(target_os = "linux")]
    {
        systemd::disable()
    }
    #[cfg(not(target_os = "linux"))]
    {
        reg::delete_value(RUN_KEY, VALUE_NAME).map_err(Failure::Other)
    }
}

/// Whether the agent starts at sign-in (the Run value is there).
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn is_on() -> bool {
    #[cfg(target_os = "linux")]
    {
        systemd::unit_path().is_ok_and(|p| p.is_file())
    }
    #[cfg(not(target_os = "linux"))]
    {
        matches!(reg::get_string(RUN_KEY, VALUE_NAME), Ok(Some(_)))
    }
}

fn on(config: Option<&Path>) -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    {
        systemd::on(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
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
}

fn off() -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    {
        systemd::off()
    }
    #[cfg(not(target_os = "linux"))]
    {
        if disable()? {
            println!("the PDM agent won't start at sign-in any more (a running agent keeps running; `pdm-agent stop` ends it)");
        } else {
            println!("the PDM agent wasn't set to start at sign-in");
        }
        Ok(())
    }
}

/// What Task Manager's flag for an entry says.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn approved_text(flag: Option<&[u8]>) -> String {
    match flag {
        None => "no flag (Windows starts it)".into(),
        Some([0x02, ..]) => "on".into(),
        Some([b, ..]) => format!("possibly turned off in Task Manager (flag {b:02X}; entries Windows starts on this PC have 02)"),
        Some([]) => "an empty flag".into(),
    }
}

fn status() -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    {
        systemd::status()
    }
    #[cfg(not(target_os = "linux"))]
    {
        status_windows()
    }
}

#[cfg(not(target_os = "linux"))]
fn status_windows() -> Result<(), Failure> {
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

/// Linux: a systemd user unit that starts `pdm-agent serve` with the user's systemd manager.
#[cfg(target_os = "linux")]
mod systemd {
    use super::config_for_login;
    use crate::Failure;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    const UNIT: &str = "pdm-agent.service";

    /// The unit file's path: `$XDG_CONFIG_HOME` when it is an absolute path, else `$HOME/.config`.
    pub fn unit_path() -> Result<PathBuf, Failure> {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let base = var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or_else(|| Failure::Other("neither XDG_CONFIG_HOME nor HOME is set, so the systemd user folder isn't known".into()))?;
        Ok(base.join("systemd").join("user").join(UNIT))
    }

    /// A path that a unit file can hold: absolute, text, and free of the characters systemd reads
    /// as specifiers, escapes or line ends.
    fn checked(what: &str, p: &Path) -> Result<String, String> {
        if !p.is_absolute() {
            return Err(format!("{what} {} isn't a full path", p.display()));
        }
        let text = p.to_str().ok_or_else(|| format!("{what} {} isn't text this agent can write", p.display()))?;
        if let Some(bad) = text.chars().find(|c| matches!(c, '%' | '"' | '\\' | '$') || c.is_control()) {
            return Err(format!("{what} {} has the character {:?}, which a systemd unit can't hold", p.display(), bad));
        }
        Ok(text.to_string())
    }

    /// The unit file's text. `data_dir` adds the `PDM_AGENT_DATA_DIR` line when it is set.
    pub fn unit_text(agent: &Path, config: &Path, data_dir: Option<&Path>) -> Result<String, String> {
        let agent = checked("the agent", agent)?;
        let config = checked("the configuration", config)?;
        let mut text = format!(
            "[Unit]\nDescription=PDM agent\n\n[Service]\nType=simple\nExecStart=\"{agent}\" serve --config \"{config}\"\nRestart=on-failure\nRestartSec=10\n"
        );
        if let Some(dir) = data_dir {
            text.push_str(&format!("Environment=\"PDM_AGENT_DATA_DIR={}\"\n", checked("the data folder", dir)?));
        }
        text.push_str("\n[Install]\nWantedBy=default.target\n");
        Ok(text)
    }

    /// `PDM_AGENT_DATA_DIR` as an absolute path, when it is set.
    fn data_dir_setting() -> Result<Option<PathBuf>, Failure> {
        match std::env::var_os("PDM_AGENT_DATA_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => std::path::absolute(dir).map(Some).map_err(|e| Failure::Other(format!("the data folder: {e}"))),
            None => Ok(None),
        }
    }

    /// Run `systemctl --user` with `args`. `None` when `systemctl` isn't there; otherwise whether it
    /// succeeded and its output (standard output, else standard error).
    fn systemctl(args: &[&str]) -> Option<(bool, String)> {
        let out = Command::new("systemctl").arg("--user").args(args).stdin(Stdio::null()).output().ok()?;
        let raw = if out.stdout.is_empty() { &out.stderr } else { &out.stdout };
        Some((out.status.success(), String::from_utf8_lossy(raw).trim().to_string()))
    }

    /// Write the unit and enable it. Returns the `ExecStart` command. When `systemctl` is missing or
    /// fails, the unit stays and the commands to run are printed.
    pub fn enable(config: Option<&Path>) -> Result<String, Failure> {
        let config = config_for_login(config)?;
        let agent = std::env::current_exe().map_err(|e| Failure::Other(format!("can't find this program: {e}")))?;
        let text = unit_text(&agent, &config, data_dir_setting()?.as_deref()).map_err(Failure::Other)?;
        let path = unit_path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Failure::Other(format!("couldn't make {}: {e}", dir.display())))?;
        }
        fs::write(&path, text).map_err(|e| Failure::Other(format!("couldn't write {}: {e}", path.display())))?;
        let reloaded = systemctl(&["daemon-reload"]).is_some_and(|(ok, _)| ok);
        let enabled = systemctl(&["enable", UNIT]).is_some_and(|(ok, _)| ok);
        if !(reloaded && enabled) {
            eprintln!("warning: the unit file is written, but systemd didn't enable it. Run these commands:");
            eprintln!("  systemctl --user daemon-reload");
            eprintln!("  systemctl --user enable {UNIT}");
        }
        Ok(format!("\"{}\" serve --config \"{}\"", agent.display(), config.display()))
    }

    /// Stop the start at sign-in: disable the unit and remove its file. `true` when the file was there.
    pub fn disable() -> Result<bool, Failure> {
        let path = unit_path()?;
        // A failure here is fine: the unit file is removed below either way.
        let _ = systemctl(&["disable", UNIT]);
        if !path.is_file() {
            return Ok(false);
        }
        fs::remove_file(&path).map_err(|e| Failure::Other(format!("couldn't remove {}: {e}", path.display())))?;
        let _ = systemctl(&["daemon-reload"]);
        Ok(true)
    }

    pub fn on(config: Option<&Path>) -> Result<(), Failure> {
        let cmd = enable(config)?;
        let path = unit_path()?;
        println!("the PDM agent unit is {}:\n  {cmd}", path.display());
        println!("Start it now: systemctl --user start pdm-agent");
        let user = std::env::var("USER").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| "<user>".into());
        println!("To keep it running with no sign-in (a headless box): loginctl enable-linger {user}");
        println!("`pdm-agent login-start off` undoes this");
        Ok(())
    }

    pub fn off() -> Result<(), Failure> {
        if disable()? {
            println!("the PDM agent won't start at sign-in any more (a running agent keeps running. `systemctl --user stop pdm-agent` ends it)");
        } else {
            println!("the PDM agent wasn't set to start at sign-in");
        }
        Ok(())
    }

    pub fn status() -> Result<(), Failure> {
        let path = unit_path()?;
        let there = path.is_file();
        println!("start at sign-in: {}", if there { "on" } else { "off" });
        println!("unit file:        {}{}", path.display(), if there { "" } else { " (missing)" });
        match systemctl(&["is-enabled", UNIT]) {
            Some((_, text)) => println!("is-enabled:       {text}"),
            None => println!("systemctl:        not found"),
        }
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    mod tests {
        use super::*;

        #[test]
        fn the_unit_text_quotes_a_path_with_a_space() {
            let text = unit_text(Path::new("/opt/PDM Tools/pdm-agent"), Path::new("/home/pe/My Config/agent.toml"), None).unwrap();
            assert!(text.contains("ExecStart=\"/opt/PDM Tools/pdm-agent\" serve --config \"/home/pe/My Config/agent.toml\"\n"), "{text}");
            assert!(text.contains("Restart=on-failure\nRestartSec=10\n"));
            assert!(text.ends_with("\n[Install]\nWantedBy=default.target\n"), "{text}");
            assert!(!text.contains("Environment="), "no data folder variable, no line");
        }

        #[test]
        fn the_data_folder_line_is_there_only_when_it_is_given() {
            let text = unit_text(Path::new("/opt/pdm-agent"), Path::new("/srv/agent.toml"), Some(Path::new("/srv/pdm data"))).unwrap();
            assert!(text.contains("\nEnvironment=\"PDM_AGENT_DATA_DIR=/srv/pdm data\"\n"), "{text}");
            let none = unit_text(Path::new("/opt/pdm-agent"), Path::new("/srv/agent.toml"), None).unwrap();
            assert!(!none.contains("Environment="));
        }

        #[test]
        fn a_path_systemd_would_read_as_a_specifier_or_escape_is_refused() {
            for bad in ['%', '"', '\\', '$', '\n', '\t', '\u{7}'] {
                let config = format!("/srv/a{bad}b/agent.toml");
                let e = unit_text(Path::new("/opt/pdm-agent"), Path::new(&config), None).unwrap_err();
                assert!(e.contains("can't hold"), "{bad:?}: {e}");
            }
            let e = unit_text(Path::new("/opt/pdm-agent"), Path::new("/srv/agent.toml"), Some(Path::new("/srv/$HOME"))).unwrap_err();
            assert!(e.contains("data folder"), "{e}");
        }

        #[test]
        fn relative_paths_are_refused() {
            assert!(unit_text(Path::new("pdm-agent"), Path::new("/srv/agent.toml"), None).unwrap_err().contains("full path"));
            assert!(unit_text(Path::new("/opt/pdm-agent"), Path::new("agent.toml"), None).unwrap_err().contains("full path"));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_quoted_absolute_and_short_enough() {
        let (launcher, config) = if cfg!(windows) {
            (r"C:\Program Files\PDM\pdm-agent-login.exe", r"C:\PDM\agent.toml")
        } else {
            ("/opt/PDM Tools/pdm-agent-login", "/srv/PDM/agent.toml")
        };
        let cmd = command_line(Path::new(launcher), Path::new(config)).unwrap();
        assert_eq!(cmd, format!("\"{launcher}\" --config \"{config}\""));
        assert_eq!(launcher_in(&cmd), Some(launcher));
        assert_eq!(config_in(&cmd), Some(config));
        assert!(command_line(Path::new("pdm-agent-login"), Path::new(config)).unwrap_err().contains("full path"));
        let quoted = if cfg!(windows) { r#"C:\a"b\agent.toml"# } else { r#"/srv/a"b/agent.toml"# };
        assert!(command_line(Path::new(launcher), Path::new(quoted)).unwrap_err().contains("quote"));
        let long = if cfg!(windows) { format!(r"C:\{}\agent.toml", "x".repeat(240)) } else { format!("/{}/agent.toml", "x".repeat(240)) };
        assert!(command_line(Path::new(launcher), Path::new(&long)).unwrap_err().contains("at most 260"));
    }

    #[test]
    fn build_folders_and_task_manager_flags() {
        let (build, release, installed) = if cfg!(windows) {
            (r"C:\src\pdm-agent\target\debug\pdm-agent-login.exe", r"C:\src\pdm-agent\Target\Release\pdm-agent-login.exe", r"C:\Program Files\PDM\pdm-agent-login.exe")
        } else {
            ("/src/pdm-agent/target/debug/pdm-agent-login", "/src/pdm-agent/Target/Release/pdm-agent-login", "/opt/PDM Tools/pdm-agent-login")
        };
        assert!(in_build_folder(Path::new(build)));
        assert!(in_build_folder(Path::new(release)));
        assert!(!in_build_folder(Path::new(installed)));
        assert_eq!(approved_text(Some(&[2, 0, 0, 0])), "on");
        assert!(approved_text(Some(&[3, 0, 0, 0])).contains("possibly turned off") && approved_text(Some(&[3])).contains("flag 03"));
        assert!(approved_text(None).contains("Windows starts it"));
    }

    #[test]
    fn a_configuration_that_couldnt_start_the_agent_is_refused() {
        let root = if cfg!(windows) { "C:/PDM" } else { "/srv/PDM" };
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("agent.toml");
        std::fs::write(&f, format!("local_root = \"{root}\"\n")).unwrap();
        let e = config_for_login(Some(&f)).err().unwrap();
        assert!(matches!(&e, Failure::Other(m) if m.contains("no [server]")));
        std::fs::write(&f, "[server]\nurl = \"https://pdm.example\"\n").unwrap();
        assert!(matches!(config_for_login(Some(&f)).err().unwrap(), Failure::Other(m) if m.contains("no local_root")));
        std::fs::write(&f, format!("local_root = \"{root}\"\n[server]\nurl = \"https://pdm.example\"\n")).unwrap();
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
