//! An MCP client: connect, `initialize`, `tools/list`, `tools/call`.

use crate::PROTOCOL_VERSION;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// The longest message line accepted from a server.
const MAX_LINE: usize = 64 * 1024 * 1024;
/// The most of an HTTP error body kept for the error message.
const MAX_ERROR_BODY: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpError {
    /// The server couldn't be started or reached.
    Start(String),
    Io(String),
    /// No answer in time.
    Timeout(String),
    /// The server ended the conversation.
    Closed(String),
    /// A message that doesn't follow the protocol.
    Protocol(String),
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    /// An HTTP error status, with the start of its body.
    Http { status: u16, body: String },
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpError::Start(e) => write!(f, "couldn't reach the MCP server: {e}"),
            McpError::Io(e) => write!(f, "MCP connection: {e}"),
            McpError::Timeout(e) => write!(f, "the MCP server didn't answer in time: {e}"),
            McpError::Closed(e) => write!(f, "the MCP server ended the connection: {e}"),
            McpError::Protocol(e) => write!(f, "the MCP server's message doesn't follow the protocol: {e}"),
            McpError::Rpc { code, message } => write!(f, "the MCP server refused ({code}): {message}"),
            McpError::Http { status, body } => write!(f, "the MCP server answered HTTP {status}: {body}"),
        }
    }
}

impl std::error::Error for McpError {}

pub type Result<T> = std::result::Result<T, McpError>;

/// Where an MCP server is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// A program to start, speaking MCP on its stdin and stdout.
    Stdio { program: String, args: Vec<String> },
    /// Newline-delimited JSON-RPC over a TCP socket (CamCraft's `--mcp-port`).
    Tcp { host: String, port: u16 },
    /// Streamable HTTP.
    Http { url: String },
}

impl Endpoint {
    /// `http://` is Streamable HTTP; `tcp://host:port` is newline JSON over TCP. `https://` is refused:
    /// this client is built without TLS, and its servers are on this computer.
    pub fn from_url(url: &str) -> Result<Endpoint> {
        if url.starts_with("https://") {
            return Err(McpError::Start(format!("`{url}`: https isn't built in; a server on this computer uses http://")));
        }
        if url.starts_with("http://") {
            return Ok(Endpoint::Http { url: url.to_string() });
        }
        if let Some(rest) = url.strip_prefix("tcp://") {
            let rest = rest.trim_end_matches('/');
            let (host, port) = rest.rsplit_once(':').ok_or_else(|| McpError::Start(format!("`{url}` needs a port: tcp://host:port")))?;
            let port = port.parse::<u16>().map_err(|_| McpError::Start(format!("`{url}`: `{port}` isn't a port number")))?;
            return Ok(Endpoint::Tcp { host: host.trim_matches(['[', ']']).to_string(), port });
        }
        Err(McpError::Start(format!("`{url}`: an MCP address starts with http:// or tcp://")))
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Stdio { program, args } => write!(f, "stdio: {program} {}", args.join(" ")),
            Endpoint::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
            Endpoint::Http { url } => f.write_str(url),
        }
    }
}

/// How messages travel.
pub trait Transport: Send {
    fn send(&mut self, message: &Value) -> Result<()>;
    /// The next message from the server, waiting up to `wait`. `None` when none came.
    fn receive(&mut self, wait: Duration) -> Result<Option<Value>>;
    /// Whether answers arrive later on their own (a stream), or only as part of `send` (HTTP).
    fn streams(&self) -> bool {
        true
    }
    /// The protocol revision agreed at `initialize`, for transports that send it along.
    fn set_protocol_version(&mut self, _version: &str) {}
}

/// Newline-delimited JSON-RPC over any byte stream: a child's stdio, a TCP socket, a pipe.
pub struct LineTransport {
    writer: Box<dyn Write + Send>,
    lines: Receiver<std::io::Result<Vec<u8>>>,
    child: Option<Child>,
    /// The socket of a TCP transport, shut down when the transport ends: a server that takes one
    /// client at a time (CamCraft's live port) is then free for the next at once. The reader, the
    /// writer and the shutdown share this one socket and never a `try_clone` copy: on Windows a copy
    /// made just after `connect_timeout` can report "not connected" (error 10057), and its shutdown
    /// then fails and sends no end of stream.
    socket: Option<Arc<TcpStream>>,
}

/// One TCP socket shared by the reader thread and the writer, without a `try_clone` copy.
struct SharedTcp(Arc<TcpStream>);

impl Read for SharedTcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for SharedTcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.0).flush()
    }
}

impl LineTransport {
    /// Over a reader and a writer. A thread reads lines, so waits can time out.
    pub fn from_rw<R: Read + Send + 'static, W: Write + Send + 'static>(reader: R, writer: W) -> LineTransport {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => return,
                    Ok(_) if line.len() > MAX_LINE => {
                        let _ = tx.send(Err(std::io::Error::other("a message line over 64 MiB")));
                        return;
                    }
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                }
            }
        });
        LineTransport { writer: Box::new(writer), lines: rx, child: None, socket: None }
    }

    /// Start `program` with `args` and speak MCP on its stdin and stdout. Its stderr is dropped,
    /// and on Windows it gets no console window.
    pub fn spawn(program: &str, args: &[String]) -> Result<LineTransport> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        LineTransport::spawn_command(cmd)
    }

    /// Start a prepared command (its own environment or folder) and speak MCP on its stdio.
    pub fn spawn_command(mut cmd: Command) -> Result<LineTransport> {
        let program = cmd.get_program().to_string_lossy().to_string();
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| McpError::Start(format!("{program}: {e}")))?;
        let stdin = child.stdin.take().ok_or_else(|| McpError::Start("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| McpError::Start("no stdout".into()))?;
        let mut t = LineTransport::from_rw(stdout, stdin);
        t.child = Some(child);
        Ok(t)
    }

    /// Connect to `host:port` (newline-delimited JSON-RPC over TCP).
    pub fn tcp(host: &str, port: u16, timeout: Duration) -> Result<LineTransport> {
        let addrs: Vec<SocketAddr> =
            (host, port).to_socket_addrs().map_err(|e| McpError::Start(format!("{host}:{port}: {e}")))?.collect();
        let addr = addrs.first().ok_or_else(|| McpError::Start(format!("{host}:{port}: no address")))?;
        let stream = TcpStream::connect_timeout(addr, timeout).map_err(|e| McpError::Start(format!("{host}:{port}: {e}")))?;
        let _ = stream.set_nodelay(true);
        let stream = Arc::new(stream);
        let mut t = LineTransport::from_rw(SharedTcp(Arc::clone(&stream)), SharedTcp(Arc::clone(&stream)));
        t.socket = Some(stream);
        Ok(t)
    }
}

impl Drop for LineTransport {
    fn drop(&mut self) {
        if let Some(s) = &self.socket {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Transport for LineTransport {
    fn send(&mut self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(message).map_err(|e| McpError::Protocol(e.to_string()))?;
        line.push(b'\n');
        self.writer.write_all(&line).and_then(|()| self.writer.flush()).map_err(|e| McpError::Io(e.to_string()))
    }

    fn receive(&mut self, wait: Duration) -> Result<Option<Value>> {
        match self.lines.recv_timeout(wait) {
            Ok(Ok(line)) => {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim();
                if text.is_empty() {
                    return Ok(None);
                }
                // A line that isn't JSON (a program logging to stdout) is skipped.
                Ok(serde_json::from_str(text).ok())
            }
            Ok(Err(e)) => Err(McpError::Io(e.to_string())),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(McpError::Closed("its output ended".into())),
        }
    }
}

/// Streamable HTTP: each message is a POST; the answer is JSON or a server-sent-event stream.
pub struct HttpTransport {
    url: String,
    agent: ureq::Agent,
    session: Option<String>,
    protocol: Option<String>,
    queue: VecDeque<Value>,
}

impl HttpTransport {
    pub fn new(url: &str, timeout: Duration) -> HttpTransport {
        // Redirects are never followed: a server on this computer must not send the agent elsewhere.
        let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(5)).timeout(timeout).redirects(0).build();
        HttpTransport { url: url.to_string(), agent, session: None, protocol: None, queue: VecDeque::new() }
    }

    fn push(&mut self, value: Value) {
        match value {
            Value::Array(items) => self.queue.extend(items),
            other => self.queue.push_back(other),
        }
    }
}

impl Transport for HttpTransport {
    fn send(&mut self, message: &Value) -> Result<()> {
        let mut req = self
            .agent
            .post(&self.url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(s) = &self.session {
            req = req.set("Mcp-Session-Id", s);
        }
        if let Some(p) = &self.protocol {
            req = req.set("MCP-Protocol-Version", p);
        }
        let resp = match req.send_string(&message.to_string()) {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => {
                let mut body = r.into_string().unwrap_or_default();
                body.truncate(MAX_ERROR_BODY);
                return Err(McpError::Http { status, body });
            }
            Err(ureq::Error::Transport(t)) => return Err(McpError::Start(t.to_string())),
        };
        if let Some(s) = resp.header("Mcp-Session-Id") {
            self.session = Some(s.to_string());
        }
        if resp.status() == 202 {
            return Ok(());
        }
        if (300..400).contains(&resp.status()) {
            let to = resp.header("Location").unwrap_or("nowhere named").to_string();
            return Err(McpError::Http { status: resp.status(), body: format!("a redirect to {to}, which the agent doesn't follow") });
        }
        let want = message.get("id").cloned();
        if resp.content_type().eq_ignore_ascii_case("text/event-stream") {
            // Read events until the answer to this request arrives; the stream may stay open.
            let mut reader = BufReader::new(resp.into_reader());
            let mut data = String::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).map_err(|e| McpError::Io(e.to_string()))?;
                let line = line.trim_end_matches(['\r', '\n']);
                if n == 0 || line.is_empty() {
                    if !data.is_empty() {
                        let value: Value = serde_json::from_str(&data).map_err(|e| McpError::Protocol(format!("an event that isn't JSON: {e}")))?;
                        let answered = want.is_some() && value.get("id") == want.as_ref() && value.get("method").is_none();
                        self.push(value);
                        data.clear();
                        if answered {
                            return Ok(());
                        }
                    }
                    if n == 0 {
                        return Ok(());
                    }
                    continue;
                }
                if let Some(rest) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
        }
        let body = resp.into_string().map_err(|e| McpError::Io(e.to_string()))?;
        if !body.trim().is_empty() {
            let value: Value = serde_json::from_str(&body).map_err(|e| McpError::Protocol(format!("a body that isn't JSON: {e}")))?;
            self.push(value);
        }
        Ok(())
    }

    fn receive(&mut self, _wait: Duration) -> Result<Option<Value>> {
        Ok(self.queue.pop_front())
    }

    fn streams(&self) -> bool {
        false
    }

    fn set_protocol_version(&mut self, version: &str) {
        self.protocol = Some(version.to_string());
    }
}

/// A tool a server offers.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What a tool call gave.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub is_error: bool,
    /// The text parts, joined by new lines.
    pub text: String,
    /// `structuredContent`, when the server gave it.
    pub structured: Option<Value>,
}

impl ToolResult {
    /// The result as a value: the structured content, else the text read as JSON, else the text.
    pub fn value(&self) -> Value {
        if let Some(v) = &self.structured {
            return v.clone();
        }
        serde_json::from_str(&self.text).unwrap_or_else(|_| Value::String(self.text.clone()))
    }
}

/// A connected, initialised MCP session.
pub struct McpClient {
    transport: Box<dyn Transport>,
    next_id: u64,
    timeout: Duration,
    pub server_name: String,
    pub server_version: String,
    pub protocol: String,
}

impl McpClient {
    /// Connect to `endpoint` and run the handshake. `timeout` bounds each request.
    pub fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<McpClient> {
        let transport: Box<dyn Transport> = match endpoint {
            Endpoint::Stdio { program, args } => Box::new(LineTransport::spawn(program, args)?),
            Endpoint::Tcp { host, port } => Box::new(LineTransport::tcp(host, *port, timeout)?),
            Endpoint::Http { url } => Box::new(HttpTransport::new(url, timeout)),
        };
        McpClient::start(transport, timeout)
    }

    /// Run the handshake over a transport.
    pub fn start(transport: Box<dyn Transport>, timeout: Duration) -> Result<McpClient> {
        let mut c = McpClient { transport, next_id: 1, timeout, server_name: String::new(), server_version: String::new(), protocol: String::new() };
        let result = c.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "pdm-agent", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        c.protocol = result.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION).to_string();
        c.server_name = result.pointer("/serverInfo/name").and_then(Value::as_str).unwrap_or_default().to_string();
        c.server_version = result.pointer("/serverInfo/version").and_then(Value::as_str).unwrap_or_default().to_string();
        let protocol = c.protocol.clone();
        c.transport.set_protocol_version(&protocol);
        c.transport.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(c)
    }

    /// Send a request and wait for its answer.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.transport.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(McpError::Timeout(format!("{method} after {} s", self.timeout.as_secs())));
            }
            let Some(msg) = self.transport.receive(left.min(Duration::from_millis(500)))? else {
                if self.transport.streams() {
                    continue;
                }
                return Err(McpError::Protocol(format!("no answer to {method} in the server's reply")));
            };
            if let Some(m) = msg.get("method").and_then(Value::as_str) {
                // A request from the server: this client offers none of those.
                if let Some(req_id) = msg.get("id") {
                    let reply = json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": format!("the PDM agent doesn't offer {m}")}});
                    self.transport.send(&reply)?;
                }
                continue;
            }
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(McpError::Rpc {
                    code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: err.get("message").and_then(Value::as_str).unwrap_or("no message").to_string(),
                });
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Every tool the server offers, across pages.
    pub fn list_tools(&mut self) -> Result<Vec<ToolInfo>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..1000 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request("tools/list", params)?;
            for t in page.get("tools").and_then(Value::as_array).into_iter().flatten() {
                let Some(name) = t.get("name").and_then(Value::as_str) else { continue };
                tools.push(ToolInfo {
                    name: name.to_string(),
                    description: t.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                    input_schema: t.get("inputSchema").cloned().unwrap_or(Value::Null),
                });
            }
            cursor = page.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Call a tool.
    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<ToolResult> {
        let r = self.request("tools/call", json!({"name": name, "arguments": arguments}))?;
        let text = r
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts.iter().filter(|p| p.get("type").and_then(Value::as_str) == Some("text")).filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
            })
            .unwrap_or_default();
        Ok(ToolResult {
            is_error: r.get("isError").and_then(Value::as_bool).unwrap_or(false),
            text,
            structured: r.get("structuredContent").cloned(),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_from_urls() {
        assert_eq!(Endpoint::from_url("http://127.0.0.1:27182/mcp").unwrap(), Endpoint::Http { url: "http://127.0.0.1:27182/mcp".into() });
        assert_eq!(Endpoint::from_url("tcp://127.0.0.1:7979").unwrap(), Endpoint::Tcp { host: "127.0.0.1".into(), port: 7979 });
        assert_eq!(Endpoint::from_url("tcp://[::1]:7979/").unwrap(), Endpoint::Tcp { host: "::1".into(), port: 7979 });
        assert!(Endpoint::from_url("tcp://127.0.0.1").is_err());
        assert!(Endpoint::from_url("ftp://127.0.0.1/").is_err());
        assert!(Endpoint::from_url("https://127.0.0.1:27182/mcp").is_err(), "no TLS in this client");
    }

    #[test]
    fn results_read_as_values() {
        let r = ToolResult { is_error: false, text: "{\"a\":1}".into(), structured: None };
        assert_eq!(r.value(), json!({"a": 1}));
        let r = ToolResult { is_error: false, text: "plain".into(), structured: None };
        assert_eq!(r.value(), json!("plain"));
        let r = ToolResult { is_error: false, text: "x".into(), structured: Some(json!({"b": 2})) };
        assert_eq!(r.value(), json!({"b": 2}));
    }
}
