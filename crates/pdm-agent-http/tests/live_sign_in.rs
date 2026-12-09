//! The device sign-in against the PDM server, when `PDM_LIVE_SERVER` and `PDM_LIVE_TOKEN_A`
//! are set (otherwise it prints "skipped"). The test approves its own code as token A's user, the
//! way that user would in the portal, keeps the token in a memory store (never the Windows
//! Credential Manager), uses it, signs in again (the earlier token is revoked), and signs out.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_http::tokens::{MemoryTokenStore, TokenStore};
use pdm_agent_http::{HttpServer, keep_sign_in, sign_out};
use std::time::Duration;

/// Approve `code` as the holder of `token`, as the portal does.
fn approve(url: &str, token: &str, code: &str) {
    let reply = ureq::post(&format!("{url}/auth/device/{code}/approve"))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .expect("the approval");
    assert_eq!(reply.status(), 200);
}

#[test]
fn live_device_sign_in_keep_replace_and_sign_out() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let (Some(url), Some(approver)) = (var("PDM_LIVE_SERVER"), var("PDM_LIVE_TOKEN_A")) else {
        eprintln!("skipped live device sign-in: set PDM_LIVE_SERVER and PDM_LIVE_TOKEN_A");
        return;
    };
    let timeout = Duration::from_secs(30);
    let who = HttpServer::connect(&url, &approver, timeout).unwrap().user().to_string();
    let store = MemoryTokenStore::default();

    let sign_in = || {
        pdm_agent_http::device_sign_in(&url, "pdm-agent live test", timeout, &mut |code, address| {
            assert_eq!(address, format!("{}/?device={code}", url.trim_end_matches('/')));
            approve(&url, &approver, code);
        })
        .unwrap()
    };
    let first = sign_in();
    assert_eq!(first.user, who);
    assert!(first.expires_at.is_some(), "device tokens expire");
    assert_eq!(keep_sign_in(&store, &url, &first, timeout).unwrap(), None);
    assert_eq!(HttpServer::connect(&url, &store.get(&url).unwrap().unwrap().token, timeout).unwrap().user(), who);

    // Signing in again replaces the kept token and revokes the first on the server.
    let second = sign_in();
    assert_ne!(second.token, first.token);
    assert_eq!(keep_sign_in(&store, &url, &second, timeout).unwrap(), None);
    assert_eq!(store.get(&url).unwrap().unwrap().token, second.token);
    let e = HttpServer::connect(&url, &first.token, timeout).err().expect("the first token is revoked");
    assert!(e.to_string().contains("pdm-agent sign-in"), "{e}");
    assert!(!e.to_string().contains(&first.token), "the token showed in an error");
    // Only that token: the new one and the approver's own sign-in still work.
    assert_eq!(HttpServer::connect(&url, &second.token, timeout).unwrap().user(), who);
    assert_eq!(HttpServer::connect(&url, &approver, timeout).unwrap().user(), who);

    // Signing out revokes the second; doing it twice is fine.
    sign_out(&url, &second.token, timeout).unwrap();
    sign_out(&url, &second.token, timeout).unwrap();
    assert!(HttpServer::connect(&url, &second.token, timeout).is_err());
    assert_eq!(HttpServer::connect(&url, &approver, timeout).unwrap().user(), who, "sign-out revokes only its own token");
}
