//! CamCraft windows the agent started, and reading them.
//!
//! - **Starting:** the agent starts each window with `--mcp-port <n>` on a free port, so it can read
//!   that window. The port is off unless asked for [code: Camcraft/crates/app/src/mcp/listen.rs].
//!   Don't set `CAMCRAFT_MCP_PORT` for the user: every window would ask for the same port.
//! - **Reading:** the live port speaks the MCP stdio framing over a loopback socket, with no token
//!   and one client at a time; an idle client is dropped. So the agent connects, calls `get_job`,
//!   and lets go, which leaves room for Claude's CamCraft MCP. Read tools only: an outside client
//!   is refused saves, posts, machine loads and file paths.
//! - **Records:** a small JSON file keeps port, job and process id for each window, so short-lived
//!   commands can find them. A window that no longer answers is dropped from it.

use pdm_agent_mcp_lite::client::{Endpoint, McpClient, McpError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRecord {
    pub port: u16,
    /// The job it was started with.
    pub job: String,
    pub pid: u32,
    /// Unix seconds.
    pub started: u64,
}

/// How long a window that doesn't answer yet is kept: it may still be starting.
pub const STARTUP_GRACE_SECS: u64 = 120;

/// A free loopback port. It is free when asked; the window takes it a moment later.
pub fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// The window on `port`'s `get_job` answer.
pub fn read_job(port: u16, timeout: Duration) -> Result<Value, ReadError> {
    let mut c = McpClient::connect(&Endpoint::Tcp { host: "127.0.0.1".into(), port }, timeout).map_err(|e| match e {
        // Nothing listens: the window is gone.
        McpError::Start(why) => ReadError::Gone(why),
        other => ReadError::Busy(other.to_string()),
    })?;
    let r = c.call_tool("get_job", json!({})).map_err(|e| ReadError::Busy(e.to_string()))?;
    if r.is_error {
        return Err(ReadError::Busy(format!("get_job: {}", r.text)));
    }
    Ok(r.value())
}

/// Why a window couldn't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Nothing listens on its port: the window is closed.
    Gone(String),
    /// It is there but didn't answer in time: most likely another client (Claude's CamCraft MCP)
    /// holds the window's one session. The window is kept.
    Busy(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Gone(why) => write!(f, "the window is gone: {why}"),
            ReadError::Busy(why) => write!(f, "the window didn't answer: {why}"),
        }
    }
}

/// The windows file.
pub struct Windows {
    file: PathBuf,
}

impl Windows {
    pub fn new(file: PathBuf) -> Windows {
        Windows { file }
    }

    pub fn load(&self) -> Vec<WindowRecord> {
        std::fs::read(&self.file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, records: &[WindowRecord]) -> Result<(), String> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_vec_pretty(records).map_err(|e| e.to_string())?;
        pdm_agent_core::fsutil::write_atomic(&self.file, &json).map_err(|e| format!("{}: {e}", self.file.display()))
    }

    pub fn add(&self, record: WindowRecord) -> Result<(), String> {
        let mut all = self.load();
        all.retain(|r| r.port != record.port);
        all.push(record);
        self.save(&all)
    }

    /// Every recorded window that is kept, with its `get_job` when it answered (`None`: busy, or
    /// still starting). A window that is gone is dropped, unless it started in the last
    /// [`STARTUP_GRACE_SECS`] (it may not listen yet).
    pub fn scan(&self, timeout: Duration) -> Vec<(WindowRecord, Option<Value>)> {
        let all = self.load();
        let now = pdm_agent_core::lock::now_secs();
        let mut kept = Vec::new();
        for r in all {
            match read_job(r.port, timeout) {
                Ok(job) => kept.push((r, Some(job))),
                // Busy (another client holds a one-client window): kept, unread this time.
                Err(ReadError::Busy(_)) => kept.push((r, None)),
                Err(ReadError::Gone(_)) if now.saturating_sub(r.started) < STARTUP_GRACE_SECS => kept.push((r, None)),
                Err(ReadError::Gone(_)) => {}
            }
        }
        let records: Vec<WindowRecord> = kept.iter().map(|(r, _)| r.clone()).collect();
        let _ = self.save(&records);
        kept
    }

    /// Every recorded window that answered, with its `get_job`.
    pub fn live(&self, timeout: Duration) -> Vec<(WindowRecord, Value)> {
        self.scan(timeout).into_iter().filter_map(|(r, j)| j.map(|j| (r, j))).collect()
    }

    /// The window that has `job` open: one that answered with it as its document, or else one that
    /// didn't answer (busy, or starting) and was started with it. `Some((record, None))` means
    /// "maybe open: can't tell", which a caller must treat as open.
    pub fn with_job(&self, job: &Path, timeout: Duration) -> Option<(WindowRecord, Option<Value>)> {
        let same = |p: &str| pdm_agent_core::paths::same_file(Path::new(p), job);
        let all = self.scan(timeout);
        if let Some((r, j)) =
            all.iter().find(|(_, j)| j.as_ref().and_then(|j| j.get("document")).and_then(Value::as_str).is_some_and(same))
        {
            return Some((r.clone(), j.clone()));
        }
        all.into_iter().find(|(r, j)| j.is_none() && same(&r.job))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_mcp_lite::server::{Handler, Tool, ToolOutput, serve};
    use std::io::BufReader;

    /// A stand-in CamCraft window: one `get_job` tool on a loopback port.
    struct FakeWindow(String);
    impl Handler for FakeWindow {
        fn server_info(&self) -> (String, String) {
            ("camcraft".into(), "0.26.0".into())
        }
        fn tools(&mut self) -> Vec<Tool> {
            vec![Tool { name: "get_job".into(), description: String::new(), input_schema: json!({"type": "object"}), read_only: true }]
        }
        fn call(&mut self, name: &str, _: &Value) -> Option<ToolOutput> {
            (name == "get_job").then(|| ToolOutput::ok(json!({"document": self.0, "models": [], "operations": []})))
        }
    }

    fn fake_window(document: &str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let doc = document.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let reader = BufReader::new(stream.try_clone().unwrap());
                let doc = doc.clone();
                std::thread::spawn(move || serve(&mut FakeWindow(doc), reader, stream));
            }
        });
        port
    }

    #[test]
    fn windows_are_read_and_dead_ones_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let w = Windows::new(dir.path().join("windows.json"));
        let port = fake_window("C:/PDM/CAM/Bracket/Bracket.camproj");
        let dead = free_port().unwrap();
        w.add(WindowRecord { port, job: "C:/PDM/CAM/Bracket/Bracket.camproj".into(), pid: 1, started: 0 }).unwrap();
        w.add(WindowRecord { port: dead, job: "C:/PDM/x.camproj".into(), pid: 2, started: 0 }).unwrap();

        // A window that just started and doesn't listen yet is kept.
        let starting = free_port().unwrap();
        w.add(WindowRecord { port: starting, job: "C:/PDM/y.camproj".into(), pid: 3, started: pdm_agent_core::lock::now_secs() }).unwrap();

        let live = w.live(Duration::from_secs(3));
        assert_eq!(live.len(), 1);
        let kept: Vec<u16> = w.load().iter().map(|r| r.port).collect();
        assert!(kept.contains(&port) && kept.contains(&starting), "{kept:?}");
        assert!(!kept.contains(&dead), "the old window that didn't answer is dropped");
        let spelled = if cfg!(windows) { r"c:\pdm\cam\bracket\BRACKET.camproj" } else { "C:/PDM/CAM/Bracket/Bracket.camproj" };
        assert!(w.with_job(Path::new(spelled), Duration::from_secs(3)).is_some());
        assert!(w.with_job(Path::new("C:/PDM/other.camproj"), Duration::from_secs(3)).is_none());
    }
}


#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod busy {
    use super::*;

    #[test]
    fn a_busy_window_is_kept_and_a_closed_one_is_gone() {
        // A listener that accepts but never answers: a one-client window whose session is taken.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(matches!(read_job(port, Duration::from_millis(500)), Err(ReadError::Busy(_))));
        let dir = tempfile::tempdir().unwrap();
        let w = Windows::new(dir.path().join("windows.json"));
        w.add(WindowRecord { port, job: "C:/PDM/busy.camproj".into(), pid: 1, started: 0 }).unwrap();
        assert!(w.live(Duration::from_millis(500)).is_empty(), "not listed while busy");
        assert_eq!(w.load().len(), 1, "but kept");
        let maybe = w.with_job(Path::new("C:/PDM/busy.camproj"), Duration::from_millis(500));
        assert!(matches!(maybe, Some((_, None))), "a busy window started with the job counts as maybe open: {maybe:?}");
        drop(listener);
        let closed = free_port().unwrap();
        assert!(matches!(read_job(closed, Duration::from_millis(500)), Err(ReadError::Gone(_))));
    }
}
