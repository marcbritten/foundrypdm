//! `pdm-agent-login`: what the per-user Run entry starts at sign-in (milestone M5, part 4).
//!
//! It starts `pdm-agent serve` from its own folder, passing its arguments on (`--config FILE`),
//! then ends. The agent gets a console of its own that is never shown (so the programs it starts
//! don't open windows of their own either), and its output goes nowhere: at sign-in nobody would
//! see it. The agent's tray and its log (`agent.log` in its data folder) say how it went; a start
//! that fails here is written to that log too.
//!
//! This program has no console window of its own (the Windows subsystem), so nothing flashes on
//! screen at sign-in. `pdm-agent` itself stays a console program, for the CLI.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn main() {
    if let Err(e) = start() {
        note(&e);
        std::process::exit(1);
    }
}

/// Keep this program's own standard handles out of the agent. Windows hands every inheritable
/// handle to a child, so an agent started by a caller with pipes (a test, a script) would hold
/// those pipes open for as long as it runs, and the caller would wait for it for ever.
#[cfg(windows)]
fn keep_own_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: this process's own standard handles; clearing the inherit flag on one that
        // isn't there fails harmlessly.
        unsafe {
            let h = GetStdHandle(which);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

fn start() -> Result<(), String> {
    #[cfg(windows)]
    keep_own_handles();
    let me = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    let name = if cfg!(windows) { "pdm-agent.exe" } else { "pdm-agent" };
    let agent = me.parent().map(|d| d.join(name)).ok_or_else(|| format!("{} has no folder", me.display()))?;
    if !agent.is_file() {
        return Err(format!("{} isn't there, so the PDM agent can't start", agent.display()));
    }
    let mut cmd = Command::new(&agent);
    cmd.arg("serve").args(std::env::args_os().skip(1)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A console that exists but is never shown.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map(drop).map_err(|e| format!("couldn't start {}: {e}", agent.display()))
}

/// Append to the agent's log, where the agent writes too.
fn note(text: &str) {
    let dir = std::env::var_os("PDM_AGENT_DATA_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("pdm-agent")));
    let Some(dir) = dir else { return };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("agent.log")) {
        let _ = writeln!(f, "{} pdm-agent-login: {text}", pdm_agent_core::lock::utc_now());
    }
}
