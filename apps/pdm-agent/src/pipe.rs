//! The always-running agent's local channel (milestone M5): a named pipe per Windows user.
//!
//! - **Who can open it:** the pipe's access list names only the user who started the agent, and
//!   network clients are refused. The first instance is created with "first instance only", so a
//!   name someone else already holds is reported, never shared.
//! - **Proof both ways:** the agent writes a fresh random token to a file in the user's data
//!   folder (`%LOCALAPPDATA%\pdm-agent`, or `PDM_AGENT_DATA_DIR`). Each side proves it can read
//!   that file with an HMAC-SHA256 over the other side's random nonce. The token itself never
//!   crosses the pipe, so a program squatting on the name learns nothing, and the bridge refuses
//!   to talk to it.
//! - **No impersonation:** a client opens the pipe at the identification level only, so whatever
//!   answers can't act as the user.
//! - **Limits:** the handshake must finish within [`HANDSHAKE_WITHIN`]; lines are capped.
//!
//! The pipe name comes from the user's SID and the data folder only, never the configuration.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    /// `\\.\pipe\pdm-agent-<SID>-<hash of the data folder>`.
    pub pipe: String,
    pub data_dir: PathBuf,
}

impl Endpoint {
    /// From `PDM_AGENT_DATA_DIR`, else `%LOCALAPPDATA%\pdm-agent`.
    pub fn from_env() -> io::Result<Endpoint> {
        let dir = match std::env::var_os("PDM_AGENT_DATA_DIR").filter(|v| !v.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => PathBuf::from(
                std::env::var_os("LOCALAPPDATA").ok_or_else(|| io::Error::other("LOCALAPPDATA isn't set; set PDM_AGENT_DATA_DIR"))?,
            )
            .join("pdm-agent"),
        };
        Endpoint::in_dir(&dir)
    }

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

#[cfg(not(windows))]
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
}
