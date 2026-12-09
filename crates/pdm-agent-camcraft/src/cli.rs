//! Finding and running CamCraft's programs, each run with a time limit.
//!
//! A clean `camcraft-cli` run prints its logs, then the last verb's JSON answer on stdout;
//! refusals go to stderr. Exit codes: 0 stood, 1 refused, 2 usage. A script that catches a refusal
//! still exits 1, so the agent reads each step's result, not the exit code alone. A script answer
//! that says `ok: false` also exits 1, so a reader takes the answer first.

use serde_json::Value;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A CamCraft build's version, `0.26.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl Version {
    /// The first build that opens a file named when the window starts (#2462).
    pub const OPENS_FILE_ARGUMENT: Version = Version(0, 25, 0);
    /// The first release whose 2D Pocket takes picked DXF chains, with islands (CamCraft #1867, PR #5029).
    pub const POCKETS_TAKE_DXF_CHAINS: Version = Version(0, 29, 0);

    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.trim().trim_start_matches('v').split('.');
        let mut n = || parts.next().and_then(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok());
        Some(Version(n()?, n()?, n()?))
    }
}

/// The version in `camcraft-cli --version` output: `camcraft-cli 0.24.0 (boa_engine)`.
pub fn parse_version_line(output: &str) -> Option<Version> {
    output.split_whitespace().find_map(Version::parse)
}

/// What a run of a program gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    /// `None` when it was stopped at the time limit.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl RunOutcome {
    /// The JSON answer on stdout: the whole output, or else its last line that reads as JSON.
    pub fn json(&self) -> Option<Value> {
        if let Ok(v) = serde_json::from_str(self.stdout.trim()) {
            return Some(v);
        }
        self.stdout.lines().rev().find_map(|l| serde_json::from_str(l.trim()).ok())
    }

    /// The last lines of stderr that say something, for an error message: colour codes taken out,
    /// and informational log lines left out.
    pub fn stderr_tail(&self) -> String {
        let clean: Vec<String> = self.stderr.lines().map(strip_ansi).filter(|l| !l.trim().is_empty() && !l.contains(" INFO ")).collect();
        clean[clean.len().saturating_sub(3)..].join(" / ")
    }
}

/// Text with terminal colour codes (`ESC [ ... m`) taken out.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Run `cmd` until it ends or `limit` passes; then stop it. Output is read as it comes, so a
/// program that writes a lot can't stall.
pub fn run(mut cmd: Command, limit: Duration) -> std::io::Result<RunOutcome> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    let read_all = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).to_string()
        })
    };
    let out = child.stdout.take().map(|s| read_all(Box::new(s)));
    let err = child.stderr.take().map(|s| read_all(Box::new(s)));
    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = out.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(RunOutcome { code, stdout, stderr, timed_out })
}

/// Where CamCraft's two programs are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CamCraftPrograms {
    pub cli: PathBuf,
    pub ui: PathBuf,
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

impl CamCraftPrograms {
    /// The configured programs; else the per-user install (`%LOCALAPPDATA%\Programs\camcraft`);
    /// else the names on the PATH. The window program defaults to the one beside the CLI.
    pub fn locate(cli: Option<&Path>, ui: Option<&Path>) -> CamCraftPrograms {
        let installed = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs").join("camcraft"));
        let cli = match cli {
            Some(c) => c.to_path_buf(),
            None => installed.as_ref().map(|d| d.join(exe("camcraft-cli"))).filter(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("camcraft-cli")),
        };
        let ui = match ui {
            Some(u) => u.to_path_buf(),
            None => cli
                .parent()
                .map(|d| d.join(exe("camcraft-ui")))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("camcraft-ui")),
        };
        CamCraftPrograms { cli, ui }
    }

    /// The installed build's version, from `camcraft-cli --version`.
    pub fn version(&self) -> Result<Version, String> {
        let mut cmd = Command::new(&self.cli);
        cmd.arg("--version");
        let out = run(cmd, Duration::from_secs(30)).map_err(|e| format!("{}: {e}", self.cli.display()))?;
        parse_version_line(&out.stdout)
            .or_else(|| parse_version_line(&out.stderr))
            .ok_or_else(|| format!("{} --version didn't give a version: {}", self.cli.display(), out.stdout.trim()))
    }

    /// Run a job script (written to `scratch`) with a time limit.
    pub fn script(&self, js: &str, scratch: &Path, limit: Duration) -> Result<RunOutcome, String> {
        std::fs::create_dir_all(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let file = scratch.join(format!("job-{}-{nanos}.js", std::process::id()));
        std::fs::write(&file, js).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut cmd = Command::new(&self.cli);
        cmd.arg("script").arg(&file);
        let out = run(cmd, limit).map_err(|e| format!("{}: {e}", self.cli.display()));
        let _ = std::fs::remove_file(&file);
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version_line("camcraft-cli 0.24.0 (boa_engine)"), Some(Version(0, 24, 0)));
        assert_eq!(parse_version_line("camcraft-cli 0.26.1"), Some(Version(0, 26, 1)));
        assert_eq!(Version::parse("v0.25.0"), Some(Version(0, 25, 0)));
        assert_eq!(parse_version_line("no version here"), None);
        assert!(Version(0, 24, 0) < Version::OPENS_FILE_ARGUMENT);
        assert!(Version(0, 26, 0) >= Version::OPENS_FILE_ARGUMENT);
    }

    #[test]
    fn json_answers_after_logs() {
        let r = RunOutcome { code: Some(0), stdout: "log line\nanother\n{\"steps\":[]}\n".into(), stderr: String::new(), timed_out: false };
        assert_eq!(r.json(), Some(serde_json::json!({"steps": []})));
        let r = RunOutcome { code: Some(1), stdout: "nothing".into(), stderr: "a\nb\nc\nd\ne\nf\n".into(), timed_out: false };
        assert_eq!(r.json(), None);
        assert_eq!(r.stderr_tail(), "d / e / f");
        // CamCraft's own log lines: colour codes out, info lines left out.
        let r = RunOutcome {
            code: Some(1),
            stdout: String::new(),
            stderr: "\u{1b}[2m2026\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m read posts\n\u{1b}[33m WARN\u{1b}[0m NC program not written\ncamcraft-cli: post: post blocked\n".into(),
            timed_out: false,
        };
        assert_eq!(r.stderr_tail(), " WARN NC program not written / camcraft-cli: post: post blocked");
    }

    #[test]
    fn a_run_past_its_limit_is_stopped() {
        #[cfg(windows)]
        let cmd = {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let started = Instant::now();
        let out = run(cmd, Duration::from_millis(500)).unwrap();
        assert!(out.timed_out && out.code.is_none());
        assert!(started.elapsed() < Duration::from_secs(15));
    }
}
