//! `pdm-agent-shell`: what the Explorer menu starts, one process for each selected file. It runs
//! `pdm-agent action <action> [<file>]` beside itself, with no console window.
//!
//! - A failed action shows a message box. A success shows nothing: the agent shows a balloon on
//!   the tray instead.
//! - When the agent is not running, a Yes/No box offers to start it. On Yes, it starts
//!   `pdm-agent-login` (no console), waits up to 30 s for the agent, and runs the action once more.
//!   The action runs only when the agent is ready.
//!
//! ```text
//! pdm-agent-shell [--config FILE] <action> [<file>]
//! ```
//!
//! This program has no console window of its own (the Windows subsystem). Exit codes: 0 done,
//! 1 failed or not started, 2 bad arguments.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// The message when the agent does not come up in time (also when it is not running after a start).
const NOT_STARTED_TEXT: &str = "The PDM agent did not start within 30 seconds. Look in its log, agent.log, in %LOCALAPPDATA%\\pdm-agent on Windows or ~/.local/share/pdm-agent elsewhere.";

/// What the helper does next, decided from the agent's answer. Pure, so it is unit tested.
#[derive(Debug, PartialEq)]
enum Reply {
    /// Success: nothing to show.
    Done,
    /// A box. `warning` picks the warning icon; otherwise the information icon.
    Show { warning: bool, title: String, text: String },
    /// The agent is not running: offer to start it.
    NotRunning { text: String },
}

/// The arguments: `[--config FILE] <action> [<file>]`.
#[derive(Debug, PartialEq)]
struct Call {
    config: Option<PathBuf>,
    action: String,
    file: Option<String>,
}

fn main() -> ExitCode {
    platform::keep_own_handles();
    let Some(call) = parse(&std::env::args().skip(1).collect::<Vec<String>>()) else {
        show(true, "The PDM menu entry is broken", "Run pdm-agent shell-menu on to write it again.");
        return ExitCode::from(2);
    };
    let agent = match sibling("pdm-agent") {
        Ok(p) => p,
        Err(why) => {
            show(true, "The PDM menu cannot reach the agent", &why);
            return ExitCode::from(1);
        }
    };
    let first = match run_action(&agent, &call.action, call.file.as_deref()) {
        Ok((code, out)) => decide(code, &out),
        Err(why) => {
            show(true, "The PDM menu cannot reach the agent", &why);
            return ExitCode::from(1);
        }
    };
    let text = match first {
        Reply::NotRunning { text } => text,
        other => return finish(other),
    };
    if !ask("PDM agent", &format!("{text}\n\nStart the PDM agent now? The action runs when it is ready.")) {
        return ExitCode::from(1);
    }
    let login = match sibling("pdm-agent-login") {
        Ok(p) => p,
        Err(why) => {
            show(true, "The PDM agent did not start", &why);
            return ExitCode::from(1);
        }
    };
    if let Err(why) = start_agent(&login, call.config.as_deref()) {
        show(true, "The PDM agent did not start", &why);
        return ExitCode::from(1);
    }
    if !wait_for_agent(&agent) {
        show(true, "The PDM agent did not start", NOT_STARTED_TEXT);
        return ExitCode::from(1);
    }
    match run_action(&agent, &call.action, call.file.as_deref()) {
        Ok((code, out)) => match decide(code, &out) {
            Reply::NotRunning { .. } => {
                show(true, "The PDM agent did not start", NOT_STARTED_TEXT);
                ExitCode::from(1)
            }
            other => finish(other),
        },
        Err(why) => {
            show(true, "The PDM menu cannot reach the agent", &why);
            ExitCode::from(1)
        }
    }
}

/// Show what a reply asks for, and give the exit code. `NotRunning` is never shown here.
fn finish(reply: Reply) -> ExitCode {
    match reply {
        Reply::Done => ExitCode::SUCCESS,
        Reply::Show { warning, title, text } => {
            show(warning, &title, &text);
            ExitCode::from(1)
        }
        Reply::NotRunning { .. } => ExitCode::from(1),
    }
}

/// Read the arguments. `None` when they do not fit the form above.
fn parse(args: &[String]) -> Option<Call> {
    let (config, rest) = match args.first().map(String::as_str) {
        Some("--config") => (Some(PathBuf::from(args.get(1)?)), &args[2..]),
        _ => (None, args),
    };
    match rest {
        [action] => Some(Call { config, action: action.clone(), file: None }),
        [action, file] => Some(Call { config, action: action.clone(), file: Some(file.clone()) }),
        _ => None,
    }
}

/// Decide from the agent's answer: its last non-empty line is the JSON answer.
fn decide(code: Option<i32>, stdout: &str) -> Reply {
    let answer = stdout.lines().rev().find(|l| !l.trim().is_empty()).and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
    let Some(v) = answer else {
        let code = code.map_or_else(|| "none".to_string(), |c| c.to_string());
        return Reply::Show {
            warning: true,
            title: "The PDM menu cannot reach the agent".into(),
            text: format!("pdm-agent.exe gave no answer (exit code {code})."),
        };
    };
    if v["ok"] == true {
        return Reply::Done;
    }
    let title = v["title"].as_str().unwrap_or("PDM agent").to_string();
    let text = v["text"].as_str().unwrap_or("The PDM agent gave no reason.").to_string();
    if v["not_running"] == true {
        return Reply::NotRunning { text };
    }
    if v["busy"] == true {
        return Reply::Show { warning: false, title, text };
    }
    Reply::Show { warning: true, title, text }
}

/// Run `pdm-agent action <action> [<file>]`. Returns its exit code and what it printed.
fn run_action(agent: &Path, action: &str, file: Option<&str>) -> Result<(Option<i32>, String), String> {
    let mut cmd = Command::new(agent);
    cmd.arg("action").arg(action);
    if let Some(f) = file {
        cmd.arg(f);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    platform::no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("couldn't run {}: {e}", agent.display()))?;
    Ok((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// Start `pdm-agent-login` with `--config FILE` when there is one. It ends at once; the agent runs on.
fn start_agent(login: &Path, config: Option<&Path>) -> Result<(), String> {
    if !login.is_file() {
        return Err(format!("{} isn't there, so the PDM agent can't start", login.display()));
    }
    let mut cmd = Command::new(login);
    if let Some(c) = config {
        cmd.arg("--config").arg(c);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    platform::no_window(&mut cmd);
    cmd.spawn().map(drop).map_err(|e| format!("couldn't start {}: {e}", login.display()))
}

/// Ask `pdm-agent agent-status` every 500 ms, for up to 30 s. `true` when the agent answers.
fn wait_for_agent(agent: &Path) -> bool {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if agent_running(agent) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn agent_running(agent: &Path) -> bool {
    let mut cmd = Command::new(agent);
    cmd.arg("agent-status").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    platform::no_window(&mut cmd);
    cmd.status().is_ok_and(|s| s.success())
}

/// A program beside this one. On Windows the name gets `.exe`.
fn sibling(base: &str) -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    let dir = me.parent().ok_or_else(|| format!("{} has no folder", me.display()))?;
    let name = if cfg!(windows) { format!("{base}.exe") } else { base.to_string() };
    Ok(dir.join(name))
}

/// Test mode (`PDM_AGENT_SHELL_TEST=1`) shows no box. It prints each box as one line instead, and
/// answers every question No. The tests use it. Nothing else sets it.
fn test_mode() -> bool {
    std::env::var("PDM_AGENT_SHELL_TEST").as_deref() == Ok("1")
}

/// Show a box with the information or the warning icon, and wait until it is closed.
fn show(warning: bool, title: &str, text: &str) {
    if test_mode() {
        let kind = if warning { "warning" } else { "info" };
        let _ = writeln!(std::io::stdout(), "BOX {kind}: {title}: {}", one_line(text));
        return;
    }
    platform::message_box(warning, &format!("PDM: {title}"), text);
}

/// Ask Yes or No. `true` only for Yes. No is the default button.
fn ask(caption: &str, question: &str) -> bool {
    if test_mode() {
        let _ = writeln!(std::io::stdout(), "ASK: {}", one_line(question));
        return false;
    }
    platform::question(caption, question)
}

/// Newlines become ` / ` so that a box is one line in test output.
fn one_line(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" / ")
}

#[cfg(windows)]
mod platform {
    use std::process::Command;

    /// Keep this program's own standard handles out of the agent it starts. Windows hands every
    /// inheritable handle to a child, so the caller would wait for the agent for as long as it runs.
    pub fn keep_own_handles() {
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

    /// A console that exists but is never shown.
    pub fn no_window(cmd: &mut Command) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn message_box(warning: bool, caption: &str, text: &str) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW};
        let icon = if warning { MB_ICONWARNING } else { MB_ICONINFORMATION };
        // SAFETY: both strings are NUL-terminated and live for the call; no owner window.
        unsafe {
            let _ = MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide(caption).as_ptr(), MB_OK | icon | MB_TOPMOST | MB_SETFOREGROUND);
        }
    }

    /// `true` only for Yes. No is the default button.
    pub fn question(caption: &str, question: &str) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
        };
        // SAFETY: both strings are NUL-terminated and live for the call; no owner window.
        let answer = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(question).as_ptr(),
                wide(caption).as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        };
        answer == IDYES
    }
}

#[cfg(not(windows))]
mod platform {
    use std::io::Write;
    use std::process::Command;

    pub fn keep_own_handles() {}

    pub fn no_window(_cmd: &mut Command) {}

    pub fn message_box(_warning: bool, caption: &str, text: &str) {
        let _ = writeln!(std::io::stderr(), "{caption}: {text}");
    }

    /// No window here: the text goes to stderr and the answer is No.
    pub fn question(caption: &str, question: &str) -> bool {
        let _ = writeln!(std::io::stderr(), "{caption}: {question} (answered No)");
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_shows_nothing() {
        assert_eq!(decide(Some(0), "{\"ok\": true, \"title\": \"Done\", \"text\": \"x\"}\n"), Reply::Done);
    }

    #[test]
    fn not_running_is_offered_to_start() {
        let out = "{\"ok\": false, \"not_running\": true, \"title\": \"Not running\", \"text\": \"The agent is off.\"}";
        assert_eq!(decide(Some(4), out), Reply::NotRunning { text: "The agent is off.".into() });
    }

    #[test]
    fn busy_is_an_information_box() {
        let out = "{\"ok\": false, \"busy\": true, \"title\": \"Busy\", \"text\": \"Wait.\"}";
        assert_eq!(decide(Some(1), out), Reply::Show { warning: false, title: "Busy".into(), text: "Wait.".into() });
    }

    #[test]
    fn failure_is_a_warning_box_with_its_title_and_text() {
        let out = "{\"ok\": false, \"title\": \"Check in\", \"text\": \"It failed.\"}";
        assert_eq!(decide(Some(1), out), Reply::Show { warning: true, title: "Check in".into(), text: "It failed.".into() });
    }

    #[test]
    fn missing_title_and_text_get_defaults() {
        assert_eq!(
            decide(Some(1), "{\"ok\": false}"),
            Reply::Show { warning: true, title: "PDM agent".into(), text: "The PDM agent gave no reason.".into() }
        );
    }

    #[test]
    fn not_json_is_a_warning_with_the_exit_code() {
        assert_eq!(
            decide(Some(2), "something else"),
            Reply::Show {
                warning: true,
                title: "The PDM menu cannot reach the agent".into(),
                text: "pdm-agent.exe gave no answer (exit code 2).".into(),
            }
        );
    }

    #[test]
    fn empty_output_without_an_exit_code_says_none() {
        assert_eq!(
            decide(None, "  \n\n"),
            Reply::Show {
                warning: true,
                title: "The PDM menu cannot reach the agent".into(),
                text: "pdm-agent.exe gave no answer (exit code none).".into(),
            }
        );
    }

    #[test]
    fn only_the_last_line_is_the_answer() {
        let out = "some log text\n{\"ok\": true}\n\n";
        assert_eq!(decide(Some(0), out), Reply::Done);
        let out = "{\"ok\": true}\nnot the answer\n";
        assert!(matches!(decide(Some(1), out), Reply::Show { warning: true, .. }));
    }

    #[test]
    fn parse_reads_the_form() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert_eq!(
            parse(&args(&["--config", "a.toml", "get", "A/B.sc"])),
            Some(Call { config: Some(PathBuf::from("a.toml")), action: "get".into(), file: Some("A/B.sc".into()) })
        );
        assert_eq!(parse(&args(&["checkout", "x"])), Some(Call { config: None, action: "checkout".into(), file: Some("x".into()) }));
        assert_eq!(parse(&args(&["pull-programs"])), Some(Call { config: None, action: "pull-programs".into(), file: None }));
        assert_eq!(parse(&args(&[])), None);
        assert_eq!(parse(&args(&["--config"])), None);
        assert_eq!(parse(&args(&["a", "b", "c"])), None);
    }
}
