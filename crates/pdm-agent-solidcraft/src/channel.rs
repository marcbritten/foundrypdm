//! SolidCraft's control channel (SolidCraft `docs/control-protocol.md`).
//!
//! - **On or off.** "Let AI agents connect" (Preferences > Assistant > Agents through MCP) is off
//!   by default; `--control PORT` opens it for one run. The agent treats "off" as normal and falls
//!   back to files and the CLI.
//! - **Finding it.** The app writes its port to `control/current.port` and a per-launch token,
//!   one line of hex, to `control/<port>.token`, in a folder only the user can read
//!   (`%LOCALAPPDATA%\SolidCraft\control` on Windows). `SOLIDCRAFT_CONTROL_DIR` moves the folder
//!   and `SOLIDCRAFT_CONTROL_TOKEN` gives the token outright. So the agent runs as the user.
//! - **Talking.** One JSON object per line. The first request on a connection carries the token
//!   as a top-level `"token"`. Replies carry the request's `id`; event lines (`{"event", "params"}`)
//!   come only after `control.subscribe` and have no `id`. The app answers `running: true` when a
//!   request is still running after 60 s, and `busy: true` while an earlier one on the same
//!   connection is.
//! - **Limits.** 16 connections at once, so the agent shares the channel with Claude's MCP.

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The channel's default port when it is turned on in Preferences.
pub const DEFAULT_PORT: u16 = 27878;
/// The app's own request line limit; no reply we accept is longer.
const MAX_LINE: usize = 16 * 1024 * 1024;
/// How long a call waits for its reply: the app answers a slow request at 60 s itself.
pub const REPLY_WAIT: Duration = Duration::from_secs(75);

/// Why a channel call didn't give a result.
#[derive(Debug)]
pub enum ChannelError {
    /// No channel to talk to: no control folder, no `current.port`, or nothing listening.
    NotRunning(String),
    /// The port is known but its token file isn't there or is empty.
    NoToken(PathBuf),
    /// The app refused the request; its own words. A wrong or stale token reads `unauthorized: …`.
    Refused(String),
    /// An earlier request on this connection is still running (`busy: true`).
    Busy(String),
    /// The app answered after 60 s that the request is still running (`running: true`). It has
    /// not failed and may still apply, so it must not simply be sent again.
    StillRunning(String),
    /// The connection closed, or a line didn't read as the protocol says.
    Protocol(String),
    Io(std::io::Error),
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning(why) => write!(f, "SolidCraft's control channel is not on: {why}"),
            Self::NoToken(path) => write!(f, "no control token at {}", path.display()),
            Self::Refused(e) => write!(f, "SolidCraft refused the request: {e}"),
            Self::Busy(e) => write!(f, "an earlier request is still running: {e}"),
            Self::StillRunning(e) => write!(f, "the request is still running in SolidCraft: {e}"),
            Self::Protocol(e) => write!(f, "control channel: {e}"),
            Self::Io(e) => write!(f, "control channel: {e}"),
        }
    }
}

impl std::error::Error for ChannelError {}

impl From<std::io::Error> for ChannelError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, ChannelError>;

/// Where a running SolidCraft listens, and the token it expects.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
    /// The token file it came from; `None` when the token came from `SOLIDCRAFT_CONTROL_TOKEN`.
    pub token_file: Option<PathBuf>,
}

impl fmt::Debug for Endpoint {
    // Never print the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint").field("port", &self.port).field("token_file", &self.token_file).finish_non_exhaustive()
    }
}

/// The control folder: `SOLIDCRAFT_CONTROL_DIR`, else the platform's default.
pub fn control_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("SOLIDCRAFT_CONTROL_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    default_control_dir()
}

#[cfg(windows)]
fn default_control_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("SolidCraft").join("control"))
}

#[cfg(target_os = "macos")]
fn default_control_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/SolidCraft/control"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn default_control_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("solidcraft").join("control"))
}

/// The newest running SolidCraft's channel, from the control folder and the environment.
pub fn discover() -> Result<Endpoint> {
    let dir = control_dir().ok_or_else(|| ChannelError::NotRunning("no control folder (LOCALAPPDATA is not set)".into()))?;
    discover_in(&dir, std::env::var("SOLIDCRAFT_CONTROL_TOKEN").ok())
}

/// [`discover`] in a given folder, with an optional token that overrides the token file.
pub fn discover_in(dir: &Path, token_override: Option<String>) -> Result<Endpoint> {
    let port_file = dir.join("current.port");
    let text = std::fs::read_to_string(&port_file)
        .map_err(|_| ChannelError::NotRunning(format!("{} doesn't exist; turn on \"Let AI agents connect\"", port_file.display())))?;
    let port = text
        .trim()
        .parse::<u16>()
        .map_err(|_| ChannelError::Protocol(format!("{} doesn't hold a port number", port_file.display())))?;
    endpoint_for(dir, port, token_override)
}

/// The endpoint for a known port: the override token, else `<port>.token` in `dir`.
pub fn endpoint_for(dir: &Path, port: u16, token_override: Option<String>) -> Result<Endpoint> {
    if let Some(token) = token_override.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        return Ok(Endpoint { port, token, token_file: None });
    }
    let token_file = dir.join(format!("{port}.token"));
    let token = std::fs::read_to_string(&token_file).map(|t| t.trim().to_string()).unwrap_or_default();
    if token.is_empty() {
        return Err(ChannelError::NoToken(token_file));
    }
    Ok(Endpoint { port, token, token_file: Some(token_file) })
}

/// The active design's id and revision (`document.revision`, `control.subscribe`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    /// Opaque; names the open design (its tab) for this run only.
    pub document_id: String,
    /// Moves whenever the design changes; never goes back.
    pub revision: u64,
}

impl Revision {
    fn from_value(v: &Value) -> Result<Revision> {
        let document_id = v.get("document_id").and_then(Value::as_str);
        let revision = v.get("revision").and_then(Value::as_u64);
        match (document_id, revision) {
            (Some(d), Some(r)) => Ok(Revision { document_id: d.to_string(), revision: r }),
            _ => Err(ChannelError::Protocol(format!("expected {{document_id, revision}}, got {v}"))),
        }
    }
}

/// A line the app sent without being asked, after `control.subscribe`.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The active design changed: an edit, undo or redo, a design opened or started, a tab switch.
    DesignChanged(Revision),
    /// A save of the design file finished (proposed upstream as R5, SolidCraft PR #21185).
    DesignSaved { document_id: String, path: Option<String>, previous_path: Option<String> },
    /// A design joined the open tabs (R5, proposed).
    DesignOpened { document_id: String, path: Option<String>, read_only: bool },
    /// A design left the open tabs (R5, proposed).
    DesignClosed { document_id: String, path: Option<String> },
    /// The connection fell behind and this many events were dropped (R5, proposed).
    Dropped { count: u64 },
    /// Any other event, kept as it came. The protocol says to ignore events one doesn't know.
    Other { event: String, params: Value },
}

impl Event {
    fn from_line(event: &str, params: Value) -> Event {
        let s = |k: &str| params.get(k).and_then(Value::as_str).map(str::to_string);
        let doc = s("document_id");
        let parsed = match (event, doc) {
            ("design.changed", _) => Revision::from_value(&params).ok().map(Event::DesignChanged),
            ("design.saved", Some(document_id)) => {
                Some(Event::DesignSaved { document_id, path: s("path"), previous_path: s("previous_path") })
            }
            ("design.opened", Some(document_id)) => Some(Event::DesignOpened {
                document_id,
                path: s("path"),
                read_only: params.get("read_only").and_then(Value::as_bool).unwrap_or(false),
            }),
            ("design.closed", Some(document_id)) => Some(Event::DesignClosed { document_id, path: s("path") }),
            ("events.dropped", _) => params.get("count").and_then(Value::as_u64).map(|count| Event::Dropped { count }),
            _ => None,
        };
        parsed.unwrap_or_else(|| Event::Other { event: event.to_string(), params })
    }
}

/// One authenticated connection. Calls are answered in order; events that arrive meanwhile are
/// kept for [`Connection::next_event`].
pub struct Connection {
    stream: BufReader<TcpStream>,
    /// Sent with the first request only.
    token: Option<String>,
    next_id: u64,
    events: VecDeque<Event>,
    /// Bytes of a line not finished when a wait for events ended.
    partial: Vec<u8>,
    reply_wait: Duration,
}

impl Connection {
    /// Connect to `endpoint` on loopback. Nothing is sent until the first call: the app closes a
    /// connection that sends nothing for 5 s.
    pub fn connect(endpoint: &Endpoint) -> Result<Connection> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port));
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| match e.kind() {
            ErrorKind::ConnectionRefused | ErrorKind::TimedOut => {
                ChannelError::NotRunning(format!("nothing listens on 127.0.0.1:{} ({e})", endpoint.port))
            }
            _ => ChannelError::Io(e),
        })?;
        stream.set_nodelay(true)?;
        Ok(Connection {
            stream: BufReader::new(stream),
            token: Some(endpoint.token.clone()),
            next_id: 1,
            events: VecDeque::new(),
            partial: Vec::new(),
            reply_wait: REPLY_WAIT,
        })
    }

    /// How long a call waits for its reply (default [`REPLY_WAIT`]).
    pub fn set_reply_wait(&mut self, wait: Duration) {
        self.reply_wait = wait;
    }

    /// How long a call waits for its reply now.
    pub fn reply_wait(&self) -> Duration {
        self.reply_wait
    }

    /// Send `method` with `params` and wait for its reply's `result`.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = json!({ "id": id, "method": method, "params": params });
        if let Some(token) = self.token.take() {
            request["token"] = Value::String(token);
        }
        let mut line = serde_json::to_vec(&request).map_err(|e| ChannelError::Protocol(e.to_string()))?;
        line.push(b'\n');
        let stream = self.stream.get_mut();
        stream.write_all(&line)?;
        stream.flush()?;

        let wait = self.reply_wait;
        loop {
            let Some(value) = self.read_line(wait)? else {
                return Err(ChannelError::Protocol(format!("no reply to {method} within {} s", wait.as_secs())));
            };
            if let Some(event) = value.get("event").and_then(Value::as_str) {
                let params = value.get("params").cloned().unwrap_or(Value::Null);
                self.events.push_back(Event::from_line(event, params));
                continue;
            }
            // A refusal of the first line (a bad token) may come without an id.
            let reply_id = value.get("id").and_then(Value::as_u64);
            if reply_id.is_some_and(|r| r != id) {
                continue;
            }
            return reply_result(value);
        }
    }

    /// `engine.execute`: run one engine command, as MCP's `execute` does.
    pub fn execute(&mut self, command: &str, params: Value) -> Result<Value> {
        self.call("engine.execute", json!({ "command": command, "params": params }))
    }

    /// `document.revision`: the active design's id and revision. Only reads, and doesn't wait
    /// behind design changes.
    pub fn revision(&mut self) -> Result<Revision> {
        Revision::from_value(&self.call("document.revision", json!({}))?)
    }

    /// `control.subscribe`: from now on this connection gets event lines. Use a connection of its
    /// own for this, since a second subscribe on it is refused.
    pub fn subscribe(&mut self) -> Result<Revision> {
        Revision::from_value(&self.call("control.subscribe", json!({}))?)
    }

    /// `ui.documents` with no action: the open tabs, their unsaved flags, the active one and
    /// whether it is read-only. Only reads.
    pub fn documents(&mut self) -> Result<Value> {
        self.call("ui.documents", json!({}))
    }

    /// `document.inspect` without the timeline or bodies: a cheap read of the active design.
    pub fn inspect_brief(&mut self) -> Result<Value> {
        self.call("document.inspect", json!({ "timeline": false, "bodies": false }))
    }

    /// Open a design in the running window (`doc.open`), read-only when asked.
    pub fn open(&mut self, path: &Path, read_only: bool) -> Result<Value> {
        self.execute("doc.open", json!({ "path": path.to_string_lossy(), "read_only": read_only }))
    }

    /// The next event: one already received, else wait up to `wait` for one. `None` when none
    /// came. A line cut off by the wait is kept and finished on the next call.
    pub fn next_event(&mut self, wait: Duration) -> Result<Option<Event>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        loop {
            let Some(value) = self.read_line(wait)? else {
                return Ok(None);
            };
            if let Some(event) = value.get("event").and_then(Value::as_str) {
                let params = value.get("params").cloned().unwrap_or(Value::Null);
                return Ok(Some(Event::from_line(event, params)));
            }
            // A reply nobody waits for (a call that gave up) is dropped.
        }
    }

    /// Read one whole line as JSON, waiting up to `wait`. `None` when the wait ran out first.
    fn read_line(&mut self, wait: Duration) -> Result<Option<Value>> {
        self.stream.get_ref().set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        loop {
            match self.stream.read_until(b'\n', &mut self.partial) {
                Ok(0) => return Err(ChannelError::Protocol("SolidCraft closed the connection".into())),
                Ok(_) if self.partial.last() == Some(&b'\n') => {
                    let line = std::mem::take(&mut self.partial);
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    return serde_json::from_str(text)
                        .map(Some)
                        .map_err(|e| ChannelError::Protocol(format!("a line that isn't JSON: {e}")));
                }
                // EOF in the middle of a line.
                Ok(_) => return Err(ChannelError::Protocol("SolidCraft closed the connection mid-line".into())),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.partial.len() > MAX_LINE {
                        return Err(ChannelError::Protocol("a reply line over 16 MiB".into()));
                    }
                    return Ok(None);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(ChannelError::Io(e)),
            }
        }
    }
}

/// A reply's `result`, or the error it carries.
fn reply_result(value: Value) -> Result<Value> {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
    let text = value.get("error").and_then(Value::as_str).unwrap_or("no error text").to_string();
    if value.get("running").and_then(Value::as_bool) == Some(true) {
        return Err(ChannelError::StillRunning(text));
    }
    if value.get("busy").and_then(Value::as_bool) == Some(true) {
        return Err(ChannelError::Busy(text));
    }
    Err(ChannelError::Refused(text))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn discovery_reads_port_and_token() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(discover_in(dir.path(), None), Err(ChannelError::NotRunning(_))));

        std::fs::write(dir.path().join("current.port"), "27900\r\n").unwrap();
        assert!(matches!(discover_in(dir.path(), None), Err(ChannelError::NoToken(_))));

        std::fs::write(dir.path().join("27900.token"), "abc123\n").unwrap();
        let ep = discover_in(dir.path(), None).unwrap();
        assert_eq!(ep.port, 27900);
        assert_eq!(ep.token, "abc123");
        assert_eq!(ep.token_file.as_deref(), Some(dir.path().join("27900.token").as_path()));
        assert!(!format!("{ep:?}").contains("abc123"), "Debug never shows the token");

        let ep = discover_in(dir.path(), Some(" override ".into())).unwrap();
        assert_eq!((ep.token.as_str(), ep.token_file), ("override", None));

        std::fs::write(dir.path().join("current.port"), "not a port").unwrap();
        assert!(matches!(discover_in(dir.path(), None), Err(ChannelError::Protocol(_))));
    }

    #[test]
    fn events_parse_and_unknown_ones_are_kept() {
        let changed = Event::from_line("design.changed", json!({"document_id": "d-1", "revision": 4}));
        assert_eq!(changed, Event::DesignChanged(Revision { document_id: "d-1".into(), revision: 4 }));

        let saved = Event::from_line(
            "design.saved",
            json!({"document_id": "d-1", "path": "C:/w/A.sc", "previous_path": null, "disk": {"len": 1}}),
        );
        assert_eq!(saved, Event::DesignSaved { document_id: "d-1".into(), path: Some("C:/w/A.sc".into()), previous_path: None });

        let opened = Event::from_line("design.opened", json!({"document_id": "d-2", "path": "C:/w/B.sc", "read_only": true}));
        assert_eq!(opened, Event::DesignOpened { document_id: "d-2".into(), path: Some("C:/w/B.sc".into()), read_only: true });

        let closed = Event::from_line("design.closed", json!({"document_id": "d-2", "path": null}));
        assert_eq!(closed, Event::DesignClosed { document_id: "d-2".into(), path: None });

        assert_eq!(Event::from_line("events.dropped", json!({"count": 3})), Event::Dropped { count: 3 });

        let other = Event::from_line("design.renamed", json!({"x": 1}));
        assert_eq!(other, Event::Other { event: "design.renamed".into(), params: json!({"x": 1}) });

        // A known event that doesn't read as documented is kept as Other, not lost.
        let odd = Event::from_line("design.changed", json!({"document_id": "d-1", "revision": "4"}));
        assert!(matches!(odd, Event::Other { .. }));
    }

    #[test]
    fn reply_errors_are_told_apart() {
        assert_eq!(reply_result(json!({"id": 1, "ok": true, "result": 5})).unwrap(), json!(5));
        assert_eq!(reply_result(json!({"id": 1, "ok": true})).unwrap(), Value::Null);
        assert!(matches!(reply_result(json!({"ok": false, "error": "unauthorized: bad token"})), Err(ChannelError::Refused(e)) if e.starts_with("unauthorized")));
        assert!(matches!(reply_result(json!({"id": 1, "ok": false, "running": true, "error": "timeout"})), Err(ChannelError::StillRunning(_))));
        assert!(matches!(reply_result(json!({"id": 1, "ok": false, "busy": true, "error": "busy"})), Err(ChannelError::Busy(_))));
    }
}
