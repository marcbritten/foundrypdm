//! Signing in to the PDM server (milestone M5).
//!
//! `sign-in` runs the browser device sign-in: the agent shows a code and opens the portal, the
//! user approves the code there, and the token that comes back is kept in the Windows Credential
//! Manager, never in a file or the configuration. `sign-out` revokes the token on the server and
//! removes it; `whoami` shows who this computer is signed in as, and whether the server agrees.

use crate::Failure;
use pdm_agent_core::config::{AgentConfig, ServerConfig};
use pdm_agent_core::server::{Holder, ServerError};
use pdm_agent_http::tokens::{StoredToken, TokenStore};
use std::time::Duration;

pub const COMMANDS: [&str; 3] = ["sign-in", "sign-out", "whoami"];

/// The configuration's `[server]`, or why there is none.
pub fn server_config(config: &AgentConfig) -> Result<&ServerConfig, Failure> {
    config.server.as_ref().ok_or_else(|| {
        Failure::Other("no [server] in the configuration: add one (see agent.example.toml), or pass --dev-server DIR".into())
    })
}

/// How long one request to the server may wait.
pub fn timeout(sc: &ServerConfig) -> Duration {
    Duration::from_secs(sc.timeout_secs.unwrap_or(60))
}

/// The sign-in file in the agent's data folder (Unix).
#[cfg(unix)]
fn file_store() -> Result<pdm_agent_http::tokens::FileTokenStore, Failure> {
    let dir = pdm_agent_core::paths::default_data_dir().map_err(Failure::Other)?;
    Ok(pdm_agent_http::tokens::FileTokenStore::new(dir))
}

/// This computer's credential store.
fn store() -> Result<Box<dyn TokenStore>, Failure> {
    #[cfg(windows)]
    {
        Ok(Box::new(pdm_agent_http::tokens::WindowsCredentialStore))
    }
    #[cfg(unix)]
    {
        Ok(Box::new(file_store()?))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(Failure::Other("signing in keeps the token in the Windows Credential Manager; this agent runs on Windows".into()))
    }
}

/// This computer's credential store, to share with the always-running agent's worker.
pub fn token_store() -> Result<std::sync::Arc<dyn TokenStore + Send + Sync>, Failure> {
    #[cfg(windows)]
    {
        Ok(std::sync::Arc::new(pdm_agent_http::tokens::WindowsCredentialStore))
    }
    #[cfg(unix)]
    {
        Ok(std::sync::Arc::new(file_store()?))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Ok(std::sync::Arc::new(pdm_agent_http::tokens::MemoryTokenStore::default()))
    }
}

/// The sign-in kept for `url`, or why there is none.
pub fn stored_sign_in(url: &str) -> Result<StoredToken, Failure> {
    store()?
        .get(url)
        .map_err(|e| Failure::Other(format!("{e}; run `pdm-agent sign-in`")))?
        .ok_or_else(|| Failure::Other(format!("not signed in to {url}: run `pdm-agent sign-in`")))
}

/// A server error for the user, naming the server.
pub fn explain(url: &str, e: ServerError) -> Failure {
    Failure::Other(format!("{url}: {e}"))
}

/// `sign-in [--no-browser]`, `sign-out`, `whoami`.
pub fn run(config: &AgentConfig, args: &[String]) -> Result<(), Failure> {
    let Some((command, rest)) = args.split_first() else { return Err(Failure::Usage) };
    let sc = server_config(config)?;
    match (command.as_str(), rest) {
        ("sign-in", []) => sign_in(sc, true).map(|()| set_up_folder(config)),
        ("sign-in", [flag]) if flag == "--no-browser" => sign_in(sc, false).map(|()| set_up_folder(config)),
        ("sign-out", []) => sign_out(sc),
        ("whoami", []) => whoami(sc),
        _ => Err(Failure::Usage),
    }
}

/// A finished sign-in: who signed in, until when, and a warning about an earlier sign-in that
/// couldn't be revoked.
pub struct SignedIn {
    pub user: String,
    pub expires_at: Option<String>,
    pub warning: Option<String>,
    /// What the server said about itself at sign-in, as one line (see `capabilities::line`).
    pub capabilities: String,
}

/// Run a device sign-in to `url` and keep the token. `show` gets the code and the portal address
/// to show the user. Returns the signed-in user, the token's expiry, and the warning from
/// `keep_sign_in` when an earlier sign-in couldn't be revoked. Errors are text that names the
/// server.
pub fn sign_in_with(url: &str, timeout: Duration, show: &mut dyn FnMut(&str, &str)) -> Result<SignedIn, String> {
    let store = store().map_err(|f| crate::failure_text(&f))?;
    let client = format!("pdm-agent on {}", Holder::this_computer().host);
    let token = pdm_agent_http::device_sign_in(url, &client, timeout, show).map_err(|e| crate::failure_text(&explain(url, e)))?;
    let warning = pdm_agent_http::keep_sign_in(store.as_ref(), url, &token, timeout)?;
    let data_dir = crate::pipe::Endpoint::from_env().ok().map(|ep| ep.data_dir);
    let capabilities = crate::capabilities::read_and_keep(data_dir.as_deref(), url, timeout);
    Ok(SignedIn { user: token.user, expires_at: token.expires_at, warning, capabilities })
}

fn sign_in(sc: &ServerConfig, browser: bool) -> Result<(), Failure> {
    let mut show = |code: &str, address: &str| {
        println!("Approve this sign-in in the PDM portal: {address}");
        println!("Check that the portal shows the code {code}. Waiting for approval...");
        if browser {
            open_in_browser(address);
        }
    };
    let signed = sign_in_with(&sc.url, timeout(sc), &mut show).map_err(Failure::Other)?;
    if let Some(warning) = &signed.warning {
        eprintln!("warning: {warning}");
    }
    let until = signed.expires_at.as_deref().map(|e| format!(", until {e}")).unwrap_or_default();
    println!("signed in to {} as {}{until}", sc.url, signed.user);
    println!("{}", signed.capabilities);
    Ok(())
}

/// After a sign-in: the user's PDM folder, its Documents shortcut and its pin, once
/// ([`crate::folder_setup`]). Says what it did; a failure doesn't undo the sign-in.
fn set_up_folder(config: &AgentConfig) {
    let Some(root) = &config.local_root else { return };
    let ep = match crate::pipe::Endpoint::from_env() {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("warning: the PDM folder wasn't set up: {e}");
            return;
        }
    };
    match crate::folder_setup::ensure(root, &ep.data_dir) {
        crate::folder_setup::Outcome::Done(what) => println!("your PDM folder: {what}"),
        crate::folder_setup::Outcome::AlreadyDone => println!("your PDM folder: {}", root.display()),
        crate::folder_setup::Outcome::Failed(why) => eprintln!("warning: {why}"),
    }
}

/// Whether `address` is a web address the agent may hand to the browser: it starts with
/// `https://` or `http://`, something follows that, and it has no space, quote mark or
/// control character.
fn is_web_address(address: &str) -> bool {
    let after_scheme = address.strip_prefix("https://").or_else(|| address.strip_prefix("http://"));
    match after_scheme {
        Some(rest) => !rest.is_empty() && !address.chars().any(|c| c == ' ' || c == '"' || c.is_control()),
        None => false,
    }
}

/// Open the portal in the default browser. If that fails, the address is already on screen.
pub(crate) fn open_in_browser(address: &str) {
    // The address is built by the agent from the configured server (https, or http on this
    // computer) and the code's letters. The check keeps anything else away from the shell.
    if !is_web_address(address) {
        eprintln!("couldn't open the browser; open the address above yourself");
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        // ShellExecute "open" gives the address to the default browser. explorer.exe opens
        // Documents for an address with a query, so it is not used.
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = address.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the buffers are NUL-terminated and live through both calls. COM is started on
        // this thread first, as ShellExecute asks, and stopped only when it started (S_OK and
        // S_FALSE both need the matching CoUninitialize; a negative HRESULT needs none).
        let shown = unsafe {
            let started = CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let shown = ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
            if started >= 0 {
                CoUninitialize();
            }
            shown
        };
        // ShellExecute returns a value above 32 when it started the browser.
        if shown as isize <= 32 {
            eprintln!("couldn't open the browser; open the address above yourself");
        }
    }
    #[cfg(target_os = "macos")]
    {
        start_quietly("open", address);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // xdg-open needs a screen. Without one the address on screen is all there is.
        let has_screen = ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()));
        if has_screen {
            start_quietly("xdg-open", address);
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = address;
    }
}

/// Start `program` with the address, with no shell and no output, and do not wait for it. A
/// failure to start prints one line; the address is already on screen.
#[cfg(unix)]
fn start_quietly(program: &str, address: &str) {
    let started = std::process::Command::new(program)
        .arg(address)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if started.is_err() {
        eprintln!("couldn't open the browser; open the address above yourself");
    }
}

fn sign_out(sc: &ServerConfig) -> Result<(), Failure> {
    let store = store()?;
    let stored = match store.get(&sc.url) {
        Ok(Some(t)) => t,
        Ok(None) => {
            println!("not signed in to {}", sc.url);
            return Ok(());
        }
        Err(e) => {
            store.delete(&sc.url).map_err(Failure::Other)?;
            println!("removed a sign-in for {} that didn't read ({e})", sc.url);
            return Ok(());
        }
    };
    let revoked = pdm_agent_http::sign_out(&sc.url, &stored.token, timeout(sc));
    store.delete(&sc.url).map_err(Failure::Other)?;
    match revoked {
        Ok(()) => {
            println!("signed out of {} ({})", sc.url, stored.user);
            Ok(())
        }
        Err(e) => Err(Failure::Other(format!(
            "removed the sign-in for {} from this computer, but the server couldn't be told ({e}); revoke the token in the portal",
            stored.user
        ))),
    }
}

fn whoami(sc: &ServerConfig) -> Result<(), Failure> {
    let stored = stored_sign_in(&sc.url)?;
    println!("server:       {}", sc.url);
    println!("signed in as: {}", stored.user);
    if let Some(e) = &stored.expires_at {
        println!("expires:      {e}");
    }
    let server = pdm_agent_http::HttpServer::connect(&sc.url, &stored.token, timeout(sc)).map_err(|e| explain(&sc.url, e))?;
    println!("server agrees: yes ({})", server.user());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_web_address;

    #[test]
    fn a_web_address_with_a_query_is_accepted() {
        assert!(is_web_address("https://pdm.example.com/?device=ABCD-1234"));
        assert!(is_web_address("http://127.0.0.1:18099/?device=TEST-0000"));
    }

    #[test]
    fn anything_else_is_refused() {
        for address in [
            r"C:\Windows\System32\cmd.exe",
            "cmd.exe",
            "file:///C:/Windows/win.ini",
            "",
            "https://",
            "http://a b",
            "http://a\"b",
            "HTTP://a",
            "ftp://a",
        ] {
            assert!(!is_web_address(address), "{address:?} must be refused");
        }
    }
}
