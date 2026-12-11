//! The always-running agent's local channel (milestone M5): a named pipe per Windows user, and a
//! Unix domain socket per user on Linux and other Unix systems.
//!
//! - **Who can open it (Windows):** the pipe's access list names only the user who started the
//!   agent, and network clients are refused. The first instance is created with "first instance
//!   only", so a name someone else already holds is reported, never shared.
//! - **Who can open it (Unix):** the socket's folder is private to the user (mode 0700, owned by
//!   the user), and the socket file is mode 0600. Each connection also checks the peer's user id.
//!   A socket file that another user made is never used.
//! - **Proof both ways:** the agent writes a fresh random token to a file in the user's data
//!   folder (`PDM_AGENT_DATA_DIR`, else `%LOCALAPPDATA%\pdm-agent` on Windows and
//!   `~/.local/share/pdm-agent` elsewhere). Each side proves it can read that file with an
//!   HMAC-SHA256 over the other side's random nonce. The token itself never
//!   crosses the pipe, so a program squatting on the name learns nothing, and the bridge refuses
//!   to talk to it.
//! - **No impersonation:** a client opens the pipe at the identification level only, so whatever
//!   answers can't act as the user.
//! - **Limits:** the handshake must finish within [`HANDSHAKE_WITHIN`]; lines are capped.
//!
//! The pipe name comes from the user's SID and the data folder only, never the configuration.
//! On Unix the socket path comes from the data folder, never the configuration. It is
//! `<data folder>/run/agent.sock` when that path is short enough. Only a longer data folder uses
//! `XDG_RUNTIME_DIR`. One agent serves each data folder: `serve` holds `<data folder>/run/serve.lock`.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The longest socket path Unix allows is about 108 bytes. Stay under this limit.
#[cfg(unix)]
const SOCKET_PATH_MAX: usize = 100;

/// The handshake must be done within this.
pub const HANDSHAKE_WITHIN: Duration = Duration::from_secs(3);
/// The longest handshake or control line.
pub const MAX_SMALL_LINE: usize = 4096;
/// The longest MCP message line.
pub const MAX_LINE: u64 = 4 * 1024 * 1024;
/// The protocol's version, in the first line.
const PROTOCOL: u64 = 1;

/// Where the agent of this user and data folder listens, and its token file.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// On Windows: `\\.\pipe\pdm-agent-<SID>-<hash of the data folder>`.
    /// On Unix: the socket file, `<data folder>/run/agent.sock` when it fits the path limit, else
    /// `<XDG_RUNTIME_DIR>/pdm-agent/<hash>.sock`.
    pub pipe: String,
    pub data_dir: PathBuf,
}

impl Endpoint {
    /// From `PDM_AGENT_DATA_DIR`, else the default data folder (see `paths::default_data_dir`).
    pub fn from_env() -> io::Result<Endpoint> {
        let dir = pdm_agent_core::paths::default_data_dir().map_err(io::Error::other)?;
        Endpoint::in_dir(&dir)
    }

    /// On Unix the socket is in the data folder when that path is short enough. A longer one goes
    /// in `XDG_RUNTIME_DIR` when that folder is private to the user. The fallback name is a hash of
    /// the data folder, as on Windows.
    #[cfg(unix)]
    pub fn in_dir(dir: &Path) -> io::Result<Endpoint> {
        let socket = socket_path(dir, runtime_dir())?;
        let pipe = socket.to_str().ok_or_else(|| io::Error::other("the agent's socket path must be UTF-8"))?.to_string();
        Ok(Endpoint { pipe, data_dir: dir.to_path_buf() })
    }

    /// On Windows the pipe name is built from the user's SID and the folder, not case-sensitive.
    #[cfg(not(unix))]
    pub fn in_dir(dir: &Path) -> io::Result<Endpoint> {
        let key = dir.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
        let digest = Sha256::digest(key.as_bytes());
        let pipe = format!(r"\\.\pipe\pdm-agent-{}-{}", sys::user_sid()?, hex(&digest[..8]));
        Ok(Endpoint { pipe, data_dir: dir.to_path_buf() })
    }

    pub fn token_file(&self) -> PathBuf {
        self.data_dir.join("pipe.token")
    }

    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("agent.log")
    }

    /// The token the running agent wrote.
    pub fn read_token(&self) -> io::Result<String> {
        Ok(std::fs::read_to_string(self.token_file())?.trim().to_string())
    }
}

/// The effective user id of this process.
#[cfg(unix)]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// The socket path for a data folder. The path under the data folder is used when it fits. Only a
/// longer one takes `runtime`, the `XDG_RUNTIME_DIR` the caller passes in. A normal data folder
/// therefore gives the same path whatever the environment says.
#[cfg(unix)]
fn socket_path(dir: &Path, runtime: Option<PathBuf>) -> io::Result<PathBuf> {
    let inside = dir.join("run").join("agent.sock");
    let socket = if inside.as_os_str().len() <= SOCKET_PATH_MAX {
        inside
    } else {
        match runtime {
            Some(runtime) => {
                let key = dir.to_str().ok_or_else(|| io::Error::other(format!("{}: the data folder path must be UTF-8 on Unix", dir.display())))?;
                // A trailing slash is the same folder, so it is not part of the name.
                let trimmed = key.trim_end_matches('/');
                let key = if trimmed.is_empty() { key } else { trimmed };
                let short = hex(&Sha256::digest(key.as_bytes())[..8]);
                runtime.join("pdm-agent").join(format!("{short}.sock"))
            }
            None => inside,
        }
    };
    if socket.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(io::Error::other(format!(
            "the agent's socket path is {} bytes, over the {SOCKET_PATH_MAX} byte limit; set a shorter PDM_AGENT_DATA_DIR",
            socket.as_os_str().len()
        )));
    }
    Ok(socket)
}

/// `XDG_RUNTIME_DIR`, when it is absolute, owned by this user and has mode 0700.
#[cfg(unix)]
fn runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !dir.is_absolute() {
        return None;
    }
    let meta = std::fs::metadata(&dir).ok()?;
    (meta.is_dir() && meta.uid() == effective_uid() && meta.mode() & 0o777 == 0o700).then_some(dir)
}

/// Make the agent's data folder, or check the one already there. On Unix the folder must belong
/// to this user. A wider mode than 0700 is narrowed to 0700.
#[cfg(unix)]
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(io::Error::other(format!("{} is not a folder", dir.display())));
            }
            if meta.uid() != effective_uid() {
                return Err(io::Error::other(format!("{} belongs to another user; not using it", dir.display())));
            }
            if meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir),
        Err(e) => Err(e),
    }
}

/// Make the agent's data folder, as before.
#[cfg(not(unix))]
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Write the token the running agent and its clients share. On Unix the file is owner-only
/// (0600), also when it was there already with a wider mode.
#[cfg(unix)]
pub fn write_token(ep: &Endpoint, token: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = ep.token_file();
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::other(format!("{} is a link; not writing the token through it", path.display())));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // O_NOFOLLOW: a link that appears after the check above is an error, not a write elsewhere.
    // The file is not truncated on open. It is cut to length after its mode is set.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::other(format!("{} isn't a plain file; not writing the token to it", path.display())));
    }
    // The mode is set on the opened file, so a link that appears after the check can't have its
    // target's mode changed.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.set_len(0)?;
    file.write_all(token.as_bytes())
}

/// The lock that allows one agent per data folder. `serve` holds it for its whole life. Only the
/// holder may remove a stale socket, so a second `serve` never takes a live agent's socket.
#[cfg(unix)]
pub struct ServeLock {
    _file: std::fs::File,
}

#[cfg(unix)]
impl ServeLock {
    /// Take the lock, or `None` when another agent holds it. The lock file is `run/serve.lock` in
    /// the data folder, private to the user, whatever the socket's place.
    pub fn take(ep: &Endpoint) -> io::Result<Option<ServeLock>> {
        use std::os::unix::fs::OpenOptionsExt;
        let run = ep.data_dir.join("run");
        sys::prepare_dir(&run)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(run.join("serve.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ServeLock { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Windows has no such lock. The pipe's first instance already allows one agent only.
#[cfg(not(unix))]
pub struct ServeLock;

#[cfg(not(unix))]
impl ServeLock {
    pub fn take(_: &Endpoint) -> io::Result<Option<ServeLock>> {
        Ok(Some(ServeLock))
    }
}

/// Write the token the running agent and its clients share.
#[cfg(not(unix))]
pub fn write_token(ep: &Endpoint, token: &str) -> io::Result<()> {
    std::fs::write(ep.token_file(), token.as_bytes())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `n` random bytes from the system's generator, as hex.
pub fn random_hex(n: usize) -> io::Result<String> {
    let mut buf = vec![0u8; n];
    sys::random(&mut buf)?;
    Ok(hex(&buf))
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

/// Equal, in time that doesn't depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn proof(token: &str, side: &str, client_nonce: &str, server_nonce: &str) -> String {
    hex(&hmac_sha256(token.as_bytes(), format!("pdm-agent {side}|{client_nonce}|{server_nonce}").as_bytes()))
}

/// What a connection is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// MCP JSON-RPC lines both ways (the bridge).
    Mcp,
    /// One control request (`status`, `stop`) and its answer.
    Control,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Mcp => "mcp",
            Mode::Control => "control",
        }
    }
}

/// One end of a connected pipe.
pub struct PipeStream {
    file: std::fs::File,
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl PipeStream {
    pub fn try_clone(&self) -> io::Result<PipeStream> {
        Ok(PipeStream { file: self.file.try_clone()? })
    }

    /// One line, read only as bytes arrive, so a silent peer can't hold this past `deadline`.
    pub fn read_line_by(&mut self, deadline: Instant, max: usize) -> io::Result<String> {
        let mut line = Vec::new();
        loop {
            match sys::available(&self.file)? {
                None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the other side closed the pipe")),
                Some(0) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer in time"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Some(_) => {
                    let mut b = [0u8; 1];
                    self.file.read_exact(&mut b)?;
                    if b[0] == b'\n' {
                        return String::from_utf8(line).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"));
                    }
                    if line.len() >= max {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                    }
                    line.push(b[0]);
                }
            }
        }
    }

    pub fn write_json(&mut self, v: &Value) -> io::Result<()> {
        let mut out = serde_json::to_vec(v).map_err(io::Error::other)?;
        out.push(b'\n');
        self.file.write_all(&out)?;
        self.file.flush()
    }
}

/// One line of at most `max` bytes, blocking. `None` at the end.
pub fn read_line<R: io::BufRead>(r: &mut R, max: u64) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let (used, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if (buf.len() + used) as u64 > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
        buf.extend_from_slice(&chunk[..used]);
        r.consume(used);
        if done {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    String::from_utf8(buf).map(|s| Some(s.trim_end_matches(['\r', '\n']).to_string())).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
}

fn parse(line: &str) -> Result<Value, String> {
    serde_json::from_str(line).map_err(|_| "the other side's handshake isn't JSON".to_string())
}

fn text(v: &Value, key: &str) -> Result<String, String> {
    v[key].as_str().map(str::to_string).ok_or_else(|| format!("the handshake has no `{key}`"))
}

/// The client's half: prove the agent knows `token`, prove we do, ask for `mode`. The agent's
/// hello (process id, version) comes back.
pub fn client_handshake(s: &mut PipeStream, token: &str, mode: Mode) -> Result<Value, String> {
    let deadline = Instant::now() + HANDSHAKE_WITHIN;
    let io = |e: io::Error| format!("the PDM agent's pipe: {e}");
    let cn = random_hex(16).map_err(io)?;
    s.write_json(&json!({ "pdm_agent": PROTOCOL, "nonce": cn })).map_err(io)?;
    let answer = parse(&s.read_line_by(deadline, MAX_SMALL_LINE).map_err(io)?)?;
    let sn = text(&answer, "nonce")?;
    if sn.len() != 32 || !same(&text(&answer, "proof")?, &proof(token, "server", &cn, &sn)) {
        return Err("the program answering on the PDM agent's pipe couldn't prove it is the agent; nothing was sent to it".into());
    }
    s.write_json(&json!({ "proof": proof(token, "client", &cn, &sn), "mode": mode.name() })).map_err(io)?;
    let hello = parse(&s.read_line_by(deadline, MAX_SMALL_LINE).map_err(io)?)?;
    if hello["ok"] != json!(true) {
        return Err(format!("the PDM agent refused the connection: {}", hello["error"].as_str().unwrap_or("no reason given")));
    }
    Ok(hello)
}

/// Why the agent didn't take a connection.
#[derive(Debug)]
pub enum Refused {
    /// The client closed before saying anything (a liveness probe, the agent waking itself).
    Closed,
    Because(String),
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused::Because(why)
    }
}

/// The agent's half: prove we know `token`, check the client does, learn its mode, and ask
/// `admit` whether to take it (a refusal goes back to the client). `hello` goes back to an
/// accepted client.
pub fn server_handshake(
    s: &mut PipeStream,
    token: &str,
    hello: &Value,
    admit: impl FnOnce(Mode) -> Result<(), String>,
) -> Result<Mode, Refused> {
    let deadline = Instant::now() + HANDSHAKE_WITHIN;
    let io = |e: io::Error| format!("handshake: {e}");
    let first = match s.read_line_by(deadline, MAX_SMALL_LINE) {
        Ok(line) => parse(&line)?,
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(Refused::Closed),
        Err(e) => return Err(io(e).into()),
    };
    if first["pdm_agent"].as_u64() != Some(PROTOCOL) {
        let _ = s.write_json(&json!({ "error": "unknown protocol" }));
        return Err(Refused::Because("a client with another protocol".into()));
    }
    let cn = text(&first, "nonce")?;
    if cn.len() != 32 {
        return Err(Refused::Because("a client nonce of the wrong size".into()));
    }
    let sn = random_hex(16).map_err(io)?;
    s.write_json(&json!({ "nonce": sn, "proof": proof(token, "server", &cn, &sn) })).map_err(io)?;
    let second = parse(&s.read_line_by(deadline, MAX_SMALL_LINE).map_err(io)?)?;
    if !same(&text(&second, "proof")?, &proof(token, "client", &cn, &sn)) {
        let _ = s.write_json(&json!({ "ok": false, "error": "the client couldn't prove it may connect" }));
        return Err(Refused::Because("a client without the token".into()));
    }
    let mode = match second["mode"].as_str() {
        Some("mcp") => Mode::Mcp,
        Some("control") => Mode::Control,
        _ => {
            let _ = s.write_json(&json!({ "ok": false, "error": "unknown mode" }));
            return Err(Refused::Because("a client asked for an unknown mode".into()));
        }
    };
    if let Err(why) = admit(mode) {
        let _ = s.write_json(&json!({ "ok": false, "error": why }));
        return Err(Refused::Because(why));
    }
    let mut reply = hello.clone();
    reply["ok"] = json!(true);
    s.write_json(&reply).map_err(io)?;
    Ok(mode)
}

/// Why the pipe couldn't be created.
#[derive(Debug)]
pub enum CreateError {
    /// Something already holds the name: the agent, or another program.
    InUse,
    Io(io::Error),
}

/// Why connecting failed.
#[derive(Debug)]
pub enum ConnectError {
    /// No agent listens.
    NotRunning,
    Io(io::Error),
}

pub use sys::{Listener, connect};

#[cfg(windows)]
mod sys {
    use super::{ConnectError, CreateError, Endpoint, PipeStream};
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
        GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    use windows_sys::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        PeekNamedPipe, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_error() -> u32 {
        // SAFETY: reads this thread's last-error value; no other call came between.
        unsafe { GetLastError() }
    }

    /// The current user's SID, `S-1-5-21-...`.
    pub fn user_sid() -> io::Result<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the current-process pseudo handle needs no closing; `token` receives a handle
        // we close below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `token` is the handle OpenProcessToken just gave us; nothing else owns it.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut buf = vec![0u8; 256];
        let mut len = 0u32;
        // SAFETY: `buf` is writable for its length, which we pass; `len` receives the size used.
        let ok = unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, buf.as_mut_ptr().cast(), buf.len() as u32, &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points into `buf`,
        // which outlives these uses; read_unaligned avoids assuming the Vec's alignment.
        let user: TOKEN_USER = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: the SID is valid (see above); `text` receives a LocalAlloc'd string freed below.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `text` is a NUL-terminated UTF-16 string from the call above.
        let sid = unsafe {
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            s
        };
        Ok(sid)
    }

    pub fn random(buf: &mut [u8]) -> io::Result<()> {
        // SAFETY: `buf` is writable for its length; a null algorithm handle with the
        // system-preferred flag is the documented way to use the default generator.
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status != 0 {
            return Err(io::Error::other(format!("the system random generator failed ({status:#x})")));
        }
        Ok(())
    }

    /// Bytes waiting to be read; `None` when the other side closed.
    pub fn available(file: &std::fs::File) -> io::Result<Option<u32>> {
        let mut avail = 0u32;
        // SAFETY: the handle is a live pipe handle owned by `file`; only the count is asked for.
        let ok = unsafe {
            PeekNamedPipe(file.as_raw_handle(), std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut())
        };
        if ok == 0 {
            return if last_error() == ERROR_BROKEN_PIPE { Ok(None) } else { Err(io::Error::last_os_error()) };
        }
        Ok(Some(avail))
    }

    /// An owned security descriptor from SDDL.
    struct Descriptor(PSECURITY_DESCRIPTOR);

    // SAFETY: the descriptor is heap memory this value owns alone; Windows only reads it when an
    // instance is created, from whichever thread holds the listener.
    unsafe impl Send for Descriptor {}

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: the descriptor was LocalAlloc'd by the conversion and is freed once.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    /// The agent's listening side. It always holds one waiting instance, so the name never
    /// lapses while the agent runs.
    pub struct Listener {
        name: Vec<u16>,
        descriptor: Descriptor,
        waiting: Option<OwnedHandle>,
    }

    impl Listener {
        /// Create the first instance. [`CreateError::InUse`] when anything holds the name.
        pub fn create(ep: &Endpoint) -> Result<Listener, CreateError> {
            // Only this user, nobody else, with no inherited entries.
            let sddl = wide(&format!("D:P(A;;GA;;;{})", user_sid().map_err(CreateError::Io)?));
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd descriptor that
            // `Descriptor` frees.
            if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
                return Err(CreateError::Io(io::Error::last_os_error()));
            }
            let mut l = Listener { name: wide(&ep.pipe), descriptor: Descriptor(sd), waiting: None };
            match l.instance(true) {
                Ok(h) => {
                    l.waiting = Some(h);
                    Ok(l)
                }
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) || e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    Err(CreateError::InUse)
                }
                Err(e) => Err(CreateError::Io(e)),
            }
        }

        fn instance(&self, first: bool) -> io::Result<OwnedHandle> {
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.descriptor.0,
                bInheritHandle: 0,
            };
            let open = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
            // SAFETY: the name is NUL-terminated and `sa` points at a live descriptor; both
            // outlive the call.
            let h = unsafe {
                CreateNamedPipeW(
                    self.name.as_ptr(),
                    open,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    64 * 1024,
                    64 * 1024,
                    0,
                    &sa,
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh handle we own.
            Ok(unsafe { OwnedHandle::from_raw_handle(h) })
        }

        /// Wait for the next client.
        pub fn accept(&mut self) -> io::Result<PipeStream> {
            let h = match self.waiting.take() {
                Some(h) => h,
                None => self.instance(false)?,
            };
            // SAFETY: `h` is a pipe instance we own; synchronous, so no OVERLAPPED.
            let ok = unsafe { ConnectNamedPipe(h.as_raw_handle(), std::ptr::null_mut()) };
            let connected = ok != 0 || last_error() == ERROR_PIPE_CONNECTED;
            let error = io::Error::last_os_error();
            // Hold the next instance before handing this one over.
            self.waiting = Some(self.instance(false)?);
            if !connected {
                return Err(error);
            }
            Ok(PipeStream { file: std::fs::File::from(h) })
        }
    }

    /// Connect to the agent, waiting up to `wait` while every instance is busy.
    pub fn connect(ep: &Endpoint, wait: Duration) -> Result<PipeStream, ConnectError> {
        let name = wide(&ep.pipe);
        let deadline = Instant::now() + wait;
        loop {
            // SAFETY: the name is NUL-terminated. SECURITY_IDENTIFICATION: whatever answers may
            // learn who we are, but can't act as us.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    std::ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                // SAFETY: a fresh handle we own.
                return Ok(PipeStream { file: std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(h) }) });
            }
            match last_error() {
                ERROR_FILE_NOT_FOUND => return Err(ConnectError::NotRunning),
                ERROR_PIPE_BUSY => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(ConnectError::Io(io::Error::new(io::ErrorKind::TimedOut, "the PDM agent is busy")));
                    }
                    // SAFETY: the name is NUL-terminated.
                    unsafe { WaitNamedPipeW(name.as_ptr(), left.as_millis().clamp(1, 60_000) as u32) };
                }
                _ => return Err(ConnectError::Io(io::Error::last_os_error())),
            }
        }
    }
}

/// Unix: a socket file in a folder that only this user can open.
#[cfg(unix)]
mod sys {
    use super::{ConnectError, CreateError, Endpoint, PipeStream, effective_uid};
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// `n` random bytes from the kernel's generator.
    pub fn random(buf: &mut [u8]) -> io::Result<()> {
        File::open("/dev/urandom")?.read_exact(buf)
    }

    /// Bytes waiting to be read. `None` when the other side hung up with none left.
    pub fn available(file: &File) -> io::Result<Option<u32>> {
        let fd = file.as_raw_fd();
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd, and a zero timeout, so the call returns at once.
        if unsafe { libc::poll(&mut pfd, 1, 0) } < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(Some(0)) } else { Err(e) };
        }
        let mut waiting: libc::c_int = 0;
        // SAFETY: FIONREAD stores one c_int at the pointer, which is valid for that size.
        if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut waiting) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if waiting > 0 {
            return Ok(Some(waiting as u32));
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR | hung_up_extra()) != 0 {
            return Ok(None);
        }
        Ok(Some(0))
    }

    /// The peer closed its write side too (Linux reports this separately from a full hang-up).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn hung_up_extra() -> libc::c_short {
        libc::POLLRDHUP
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn hung_up_extra() -> libc::c_short {
        0
    }

    /// Whether the peer of a connected socket runs as this user.
    fn peer_is_us(stream: &UnixStream) -> bool {
        matches!(peer_uid(stream.as_raw_fd()), Ok(uid) if uid == effective_uid())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn peer_uid(fd: RawFd) -> io::Result<u32> {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` are valid for the sizes given. SO_PEERCRED writes one ucred.
        let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly"))]
    fn peer_uid(fd: RawFd) -> io::Result<u32> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: both out pointers are valid for the types the call writes.
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )))]
    fn peer_uid(_: RawFd) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this system cannot read the peer's user id"))
    }

    /// The folder holds the socket. It must be ours and private (mode 0700), or it is made so.
    pub(super) fn prepare_dir(dir: &Path) -> io::Result<()> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::other(format!("{} is not a folder; not using it", dir.display())));
                }
                if meta.uid() != effective_uid() {
                    return Err(io::Error::other(format!("{} belongs to another user; not using it", dir.display())));
                }
                if meta.mode() & 0o077 != 0 {
                    return Err(io::Error::other(format!("{} is open to other users (mode {:o}); it must be 0700", dir.display(), meta.mode() & 0o777)));
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new().recursive(true).mode(0o700).create(dir),
            Err(e) => Err(e),
        }
    }

    /// The agent's listening side. The socket file is removed when the listener goes, if it is
    /// still the file this listener made.
    pub struct Listener {
        listener: UnixListener,
        path: PathBuf,
        /// Device and inode of the socket file.
        id: (u64, u64),
    }

    impl Listener {
        /// Create the socket. [`CreateError::InUse`] when a live agent answers at the path. The
        /// caller must hold the [`ServeLock`] of this data folder, because a stale socket is removed.
        pub fn create(ep: &Endpoint) -> Result<Listener, CreateError> {
            let path = PathBuf::from(&ep.pipe);
            let dir = path.parent().ok_or_else(|| CreateError::Io(io::Error::other("the socket path has no folder")))?;
            prepare_dir(dir).map_err(CreateError::Io)?;
            match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    // Only a socket of this user is ours to reuse or remove.
                    if !meta.file_type().is_socket() || meta.uid() != effective_uid() {
                        return Err(CreateError::Io(io::Error::other(format!("{} is not a socket of this user; not replacing it", path.display()))));
                    }
                    match UnixStream::connect(&path) {
                        Ok(_probe) => return Err(CreateError::InUse),
                        Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
                            // No listener: the socket is stale, left by an agent that ended.
                            fs::remove_file(&path).map_err(CreateError::Io)?;
                        }
                        Err(e) => return Err(CreateError::Io(e)),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(CreateError::Io(e)),
            }
            // Another agent that started at the same moment may have bound the path already.
            let listener = UnixListener::bind(&path).map_err(|e| match e.kind() {
                io::ErrorKind::AddrInUse => CreateError::InUse,
                _ => CreateError::Io(e),
            })?;
            let made = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).and_then(|()| fs::symlink_metadata(&path));
            match made {
                Ok(meta) => Ok(Listener { listener, path, id: (meta.dev(), meta.ino()) }),
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    Err(CreateError::Io(e))
                }
            }
        }

        /// Wait for the next client of this user. A connection from another user is dropped.
        pub fn accept(&mut self) -> io::Result<PipeStream> {
            loop {
                let (stream, _) = self.listener.accept()?;
                if peer_is_us(&stream) {
                    return Ok(PipeStream { file: File::from(OwnedFd::from(stream)) });
                }
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if let Ok(meta) = fs::symlink_metadata(&self.path)
                && (meta.dev(), meta.ino()) == self.id
            {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    /// Connect to the agent, retrying for up to `wait` when the connect itself is interrupted.
    pub fn connect(ep: &Endpoint, wait: Duration) -> Result<PipeStream, ConnectError> {
        let path = PathBuf::from(&ep.pipe);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == effective_uid() => {}
            Ok(_) => {
                return Err(ConnectError::Io(io::Error::other(format!("{} is not a socket of this user; not connecting", path.display()))));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ConnectError::NotRunning),
            Err(e) => return Err(ConnectError::Io(e)),
        }
        let deadline = Instant::now() + wait;
        let stream = loop {
            match UnixStream::connect(&path) {
                Ok(s) => break s,
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
                    return Err(ConnectError::NotRunning);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(ConnectError::Io(e)),
            }
        };
        if !peer_is_us(&stream) {
            return Err(ConnectError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "the socket answers for another user; not talking to it")));
        }
        Ok(PipeStream { file: File::from(OwnedFd::from(stream)) })
    }
}

/// Other systems have no channel yet.
#[cfg(not(any(windows, unix)))]
mod sys {
    use super::{ConnectError, CreateError, Endpoint, PipeStream};
    use std::io;
    use std::time::Duration;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "the always-running agent's pipe is Windows only")
    }
    pub fn user_sid() -> io::Result<String> {
        Err(unsupported())
    }
    pub fn random(_: &mut [u8]) -> io::Result<()> {
        Err(unsupported())
    }
    pub fn available(_: &std::fs::File) -> io::Result<Option<u32>> {
        Err(unsupported())
    }
    pub struct Listener;
    impl Listener {
        pub fn create(_: &Endpoint) -> Result<Listener, CreateError> {
            Err(CreateError::Io(unsupported()))
        }
        pub fn accept(&mut self) -> io::Result<PipeStream> {
            Err(unsupported())
        }
    }
    pub fn connect(_: &Endpoint, _: Duration) -> Result<PipeStream, ConnectError> {
        Err(ConnectError::Io(unsupported()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 1 and test case 6 (a key longer than the block).
        assert_eq!(hex(&hmac_sha256(&[0x0b; 20], b"Hi There")), "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
        assert_eq!(
            hex(&hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_names_follow_the_folder_and_user() {
        let a = Endpoint::in_dir(Path::new("C:/Users/x/AppData/Local/pdm-agent")).unwrap();
        let b = Endpoint::in_dir(Path::new(r"c:\users\x\appdata\local\pdm-agent\")).unwrap();
        let c = Endpoint::in_dir(Path::new("C:/scratch/agent")).unwrap();
        assert_eq!(a.pipe, b.pipe, "the same folder however it is spelled");
        assert_ne!(a.pipe, c.pipe);
        assert!(a.pipe.starts_with(r"\\.\pipe\pdm-agent-S-1-"), "{}", a.pipe);
        assert_eq!(random_hex(16).unwrap().len(), 32);
        assert_ne!(random_hex(16).unwrap(), random_hex(16).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_paths_follow_the_folder() {
        let a = Endpoint::in_dir(Path::new("/scratch/agent-a")).unwrap();
        let b = Endpoint::in_dir(Path::new("/scratch/agent-b")).unwrap();
        assert_ne!(a.pipe, b.pipe, "two folders, two sockets");
        assert!(a.pipe.len() <= SOCKET_PATH_MAX, "{}", a.pipe);
        // A long folder with no runtime folder is refused. With one, it gets a short name.
        let long = format!("/scratch/{}", "x".repeat(120));
        let refused = socket_path(Path::new(&long), None).err().unwrap();
        assert!(refused.to_string().contains("PDM_AGENT_DATA_DIR"), "{refused}");
        let runtime = socket_path(Path::new(&long), Some(PathBuf::from("/run/user/1000"))).unwrap();
        assert!(runtime.starts_with("/run/user/1000/pdm-agent/"), "{}", runtime.display());
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_path_does_not_depend_on_xdg_runtime_dir() {
        // The environment is not changed here. The runtime folder is passed in as a value.
        let dir = Path::new("/scratch/agent-a");
        let with = socket_path(dir, Some(PathBuf::from("/run/user/1000"))).unwrap();
        let without = socket_path(dir, None).unwrap();
        assert_eq!(with, without);
        assert_eq!(with, Path::new("/scratch/agent-a/run/agent.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn a_trailing_slash_gives_the_same_fallback_socket() {
        let long = format!("/{}", "x".repeat(120));
        let runtime = Some(PathBuf::from("/run/user/1000"));
        let plain = socket_path(Path::new(&long), runtime.clone()).unwrap();
        let slashed = socket_path(Path::new(&format!("{long}/")), runtime).unwrap();
        assert_eq!(plain, slashed);
    }

    #[cfg(unix)]
    mod unix_socket {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        /// An endpoint in a fresh folder, with the socket under the folder itself. The socket is
        /// not in `XDG_RUNTIME_DIR`, so these tests never touch a folder that other agents use.
        fn endpoint(dir: &tempfile::TempDir) -> Endpoint {
            let data = dir.path().join("data");
            std::fs::create_dir_all(&data).unwrap();
            Endpoint { pipe: data.join("run").join("agent.sock").display().to_string(), data_dir: data }
        }

        #[test]
        fn a_client_and_the_agent_exchange_one_line() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            let token = "t".repeat(64);
            std::fs::write(ep.token_file(), &token).unwrap();
            let mut listener = Listener::create(&ep).ok().unwrap();
            let server_token = token.clone();
            let server = std::thread::spawn(move || {
                let mut s = listener.accept().unwrap();
                let mode = server_handshake(&mut s, &server_token, &json!({ "pid": 1 }), |_| Ok(()));
                assert_eq!(mode.ok(), Some(Mode::Control));
                let line = s.read_line_by(Instant::now() + Duration::from_secs(3), MAX_SMALL_LINE).unwrap();
                s.write_json(&json!({ "ok": true, "got": line })).unwrap();
            });
            let mut c = connect(&ep, Duration::from_secs(2)).unwrap();
            let hello = client_handshake(&mut c, &token, Mode::Control).unwrap();
            assert_eq!(hello["ok"], json!(true));
            c.write_json(&json!({ "cmd": "status" })).unwrap();
            let answer: Value = serde_json::from_str(&c.read_line_by(Instant::now() + Duration::from_secs(3), MAX_SMALL_LINE).unwrap()).unwrap();
            assert!(answer["got"].as_str().unwrap_or("").contains("\"cmd\":\"status\""), "{answer}");
            server.join().unwrap();
        }

        fn mode_of(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn a_new_data_folder_and_token_are_private() {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            prepare_data_dir(&data).unwrap();
            assert_eq!(mode_of(&data), 0o700);
            let ep = Endpoint { pipe: data.join("run").join("agent.sock").display().to_string(), data_dir: data.clone() };
            write_token(&ep, "abc").unwrap();
            assert_eq!(mode_of(&ep.token_file()), 0o600);
            assert_eq!(ep.read_token().unwrap(), "abc");
        }

        #[test]
        fn an_existing_wide_data_folder_of_this_user_is_narrowed() {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            std::fs::create_dir_all(&data).unwrap();
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
            prepare_data_dir(&data).unwrap();
            assert_eq!(mode_of(&data), 0o700);
        }

        #[test]
        fn an_existing_wide_token_file_is_narrowed_before_the_write() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            std::fs::write(ep.token_file(), "old").unwrap();
            std::fs::set_permissions(ep.token_file(), std::fs::Permissions::from_mode(0o644)).unwrap();
            write_token(&ep, "new").unwrap();
            assert_eq!(mode_of(&ep.token_file()), 0o600);
            assert_eq!(ep.read_token().unwrap(), "new");
        }

        #[test]
        fn a_token_link_is_refused_and_its_target_keeps_its_mode() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            let other = tempfile::tempdir().unwrap();
            let target = other.path().join("target");
            std::fs::write(&target, "keep").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::os::unix::fs::symlink(&target, ep.token_file()).unwrap();
            assert!(write_token(&ep, "x").is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            assert_eq!(mode_of(&target), 0o644);
        }

        #[test]
        fn a_second_listener_is_refused_while_the_first_runs() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            let _first = Listener::create(&ep).ok().unwrap();
            assert!(matches!(Listener::create(&ep), Err(CreateError::InUse)));
        }

        #[test]
        fn a_second_serve_on_one_data_folder_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            // A second endpoint for the same folder, as a second `serve` would make.
            let again = Endpoint { pipe: ep.pipe.clone(), data_dir: ep.data_dir.clone() };
            let Some(first) = ServeLock::take(&ep).unwrap() else { panic!("the first serve gets the lock") };
            assert!(ServeLock::take(&again).unwrap().is_none(), "the second serve is refused");
            drop(first);
            assert!(ServeLock::take(&again).unwrap().is_some(), "the lock is free once the first serve ends");
        }

        #[test]
        fn a_stale_socket_does_not_stop_a_new_listener() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            let parent = Path::new(&ep.pipe).parent().unwrap().to_path_buf();
            std::fs::create_dir_all(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            drop(UnixListener::bind(&ep.pipe).unwrap());
            assert!(std::fs::symlink_metadata(&ep.pipe).is_ok(), "the stale socket file is still there");
            let _l = Listener::create(&ep).ok().unwrap();
        }

        #[test]
        fn a_folder_open_to_other_users_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            let parent = Path::new(&ep.pipe).parent().unwrap().to_path_buf();
            std::fs::create_dir_all(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(Listener::create(&ep), Err(CreateError::Io(_))));
        }

        #[test]
        fn connect_with_no_agent_says_not_running() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            assert!(matches!(connect(&ep, Duration::from_millis(200)), Err(ConnectError::NotRunning)));
        }

        #[test]
        fn the_socket_file_is_private_and_goes_with_the_listener() {
            let dir = tempfile::tempdir().unwrap();
            let ep = endpoint(&dir);
            {
                let _l = Listener::create(&ep).ok().unwrap();
                let mode = std::fs::metadata(&ep.pipe).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "the socket file is owner-only");
            }
            assert!(std::fs::symlink_metadata(&ep.pipe).is_err(), "the listener removed its socket file");
        }
    }
}
