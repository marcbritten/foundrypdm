//! End-to-end checks of mail: the mail settings, the test send, the invitation and the password
//! links. The test runs a fake SMTP server, and the server under test sends its mail to it. The
//! fake server speaks plain SMTP only: no STARTTLS and no AUTH. The mail settings use no TLS and no
//! sign-in, so no secret and no settings key are needed.
//!
//! Checks:
//!   1. PUT /settings/mail as admin: 200. GET shows the mode and the host. An unknown mode: 400.
//!      An editor gets 403 on GET and on PUT.
//!   2. POST /settings/mail/test: the message reaches the admin's address with the test text. The
//!      fake server records the EHLO name.
//!   3. POST /users/invite: 200. The mail reaches the new address. Its body holds a portal link
//!      and no password. The link sets a password, and the password signs in.
//!   4. POST /users/{id}/password-link with send true: the mail arrives, its link sets a new
//!      password, and the old password stops working. A used link is refused as link_unusable.
//!   5. A request with a forged Host header does not change the link in the mail.
//!   6. A recipient that the fake server refuses (550): the test send and the invitation report
//!      the failure. The invited user is left with no password, and an admin can send a new link.
//!
//! Environment:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080). It is also the portal address that the
//!                          mail settings give to the links (login_url).
//!   PDM_E2E_ADMIN_TOKEN    an admin's API token
//!   PDM_E2E_SMTP_BIND      where the fake SMTP server listens (default 127.0.0.1:0, a free port).
//!                          When the server runs in a container, bind the address of the Docker
//!                          bridge on the host, so the container can reach the fake server.
//!   PDM_E2E_SMTP_HOST      the host name the server uses to reach the fake server (default
//!                          127.0.0.1). In a container, give the host name that the container uses
//!                          for the host.
//!
//! The tests share the org's mail settings, so run them one at a time (--test-threads 1). Each
//! test puts the mail settings back to the values that GET showed at its start. The stored
//! password is not returned by GET, so a password that was set at the start stays as it is.
//!
//! cargo test -p pdm-server --test e2e_mail -- --ignored --test-threads 1

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// The sender address the tests set in the mail settings.
const FROM: &str = "pdm-e2e@example.test";
/// How long a test waits for a mail to arrive.
const WAIT: Duration = Duration::from_secs(20);

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

/// Whether to run (`PDM_E2E=1`).
fn enabled() -> bool {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return false;
    }
    true
}

/// One API call. Returns the status and the JSON answer (null when there is none).
async fn call(
    client: &Client,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = client.request(method, format!("{}{path}", base()));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap_or_else(|e| panic!("{path}: {e}"));
    let status = r.status();
    let value: Value = r.json().await.unwrap_or(Value::Null);
    (status, value)
}

/// The error code of an error answer, or an empty text.
fn err_code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

/// The error message of an error answer, or an empty text.
fn err_message(v: &Value) -> &str {
    v["error"]["message"].as_str().unwrap_or("")
}

/// A new editor with a password. It returns (user id, email, password).
async fn make_editor(client: &Client, admin: &str, tag: &str) -> (String, String, String) {
    let email = format!("mail-{tag}-{}@example.test", uuid::Uuid::new_v4());
    let password = format!("pw-{}", uuid::Uuid::new_v4());
    let (s, v) = call(
        client,
        Method::POST,
        "/users",
        Some(admin),
        Some(json!({ "email": email, "display_name": tag, "role": "editor", "password": password })),
    )
    .await;
    assert!(s.is_success(), "create user: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    (id, email, password)
}

/// A web sign-in token, or None when the sign-in is refused.
async fn sign_in(client: &Client, email: &str, password: &str) -> Option<String> {
    let r = client
        .post(format!("{}/auth/login", base()))
        .json(&json!({ "username": email, "password": password }))
        .send()
        .await
        .expect("POST /auth/login");
    if !r.status().is_success() {
        return None;
    }
    let body: Value = r.json().await.expect("login JSON");
    body["token"].as_str().map(str::to_string)
}

/// The mail settings for the fake server: plain SMTP, no sign-in, and the portal address.
fn smtp_settings(fake: &FakeSmtp) -> Value {
    json!({
        "mode": "smtp",
        "host": fake.host,
        "port": fake.port,
        "tls": "none",
        "username": "",
        "from": FROM,
        "login_url": base(),
    })
}

/// Puts the mail settings back to the values that GET showed at the start.
async fn restore_mail(client: &Client, admin: &str, start: &Value) {
    let body = json!({
        "mode": start["mode"],
        "host": start["host"],
        "port": start["port"],
        "username": start["username"],
        "from": start["from"],
        "tls": start["tls"],
        "login_url": start["login_url"],
    });
    let (s, v) = call(client, Method::PUT, "/settings/mail", Some(admin), Some(body)).await;
    assert!(s.is_success(), "restore mail settings: {s} {v}");
    if start["password_set"] == json!(true) {
        eprintln!("the mail password was set at the start and is kept as it was");
    }
}

/// The value between the first `<` and `>`, or the trimmed text when there are none.
fn angle(text: &str) -> String {
    match (text.find('<'), text.find('>')) {
        (Some(a), Some(b)) if a < b => text[a + 1..b].trim().to_string(),
        _ => text.trim().to_string(),
    }
}

/// The text after the first `n` bytes of an SMTP command, or an empty text.
fn rest(cmd: &str, n: usize) -> &str {
    cmd.get(n..).unwrap_or("")
}

/// Decodes quoted-printable text. A soft line break (`=` at a line end) adds nothing.
fn qp_decode(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'=' {
            if i + 1 < b.len() && b[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < b.len() {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
                if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decodes standard base64. Spaces, line breaks and `=` are skipped.
fn b64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    out
}

/// One message the fake server received.
#[derive(Clone, Debug)]
struct Mail {
    from: String,
    rcpt: Vec<String>,
    /// The raw message: headers, a blank line and the body. Lines end with a line feed.
    data: String,
}

impl Mail {
    /// The body as text. A quoted-printable or base64 body is decoded.
    fn body(&self) -> String {
        let (head, body) = self.data.split_once("\n\n").unwrap_or((self.data.as_str(), ""));
        let encoding = head
            .lines()
            .find_map(|l| {
                let lower = l.to_ascii_lowercase();
                lower.strip_prefix("content-transfer-encoding:").map(|v| v.trim().to_string())
            })
            .unwrap_or_default();
        match encoding.as_str() {
            "quoted-printable" => qp_decode(body),
            "base64" => String::from_utf8_lossy(&b64_decode(body)).into_owned(),
            _ => body.to_string(),
        }
    }
}

/// A fake SMTP server. It runs in the test process until the test ends.
#[derive(Clone)]
struct FakeSmtp {
    /// The port the server listens on. The server under test gets this port.
    port: u16,
    /// The host name the server under test uses to reach the fake server.
    host: String,
    mails: Arc<Mutex<Vec<Mail>>>,
    ehlo: Arc<Mutex<Vec<String>>>,
}

impl FakeSmtp {
    /// Starts the server. With `refuse_rcpt`, every RCPT TO gets 550.
    async fn start(refuse_rcpt: bool) -> FakeSmtp {
        let bind = std::env::var("PDM_E2E_SMTP_BIND").unwrap_or_else(|_| "127.0.0.1:0".into());
        let listener = TcpListener::bind(&bind)
            .await
            .unwrap_or_else(|e| panic!("bind the fake SMTP server at {bind}: {e}"));
        let port = listener.local_addr().expect("local address").port();
        let host = std::env::var("PDM_E2E_SMTP_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let fake = FakeSmtp {
            port,
            host,
            mails: Arc::new(Mutex::new(Vec::new())),
            ehlo: Arc::new(Mutex::new(Vec::new())),
        };
        let state = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = state.clone();
                tokio::spawn(async move { session(stream, s, refuse_rcpt).await });
            }
        });
        fake
    }

    /// How many messages arrived so far.
    fn mail_count(&self) -> usize {
        self.mails.lock().expect("mail list").len()
    }

    /// The EHLO (or HELO) names the server sent.
    fn ehlo_names(&self) -> Vec<String> {
        self.ehlo.lock().expect("EHLO list").clone()
    }

    /// The first message to `addr` that arrived after the first `after` messages. Waits up to 20 s.
    async fn wait_for(&self, addr: &str, after: usize) -> Mail {
        let deadline = Instant::now() + WAIT;
        loop {
            let found = self
                .mails
                .lock()
                .expect("mail list")
                .iter()
                .skip(after)
                .find(|m| m.rcpt.iter().any(|r| r.eq_ignore_ascii_case(addr)))
                .cloned();
            if let Some(mail) = found {
                return mail;
            }
            assert!(Instant::now() < deadline, "no mail to {addr} within 20 s");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// One SMTP conversation. The server offers no STARTTLS and no AUTH.
async fn session(stream: TcpStream, fake: FakeSmtp, refuse_rcpt: bool) {
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r);
    let mut from = String::new();
    let mut rcpt: Vec<String> = Vec::new();
    if w.write_all(b"220 fake.test ESMTP ready\r\n").await.is_err() {
        return;
    }
    loop {
        let mut line = String::new();
        match lines.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let cmd = line.trim_end_matches(['\r', '\n']).to_string();
        let upper = cmd.to_ascii_uppercase();
        let reply: String = if upper.starts_with("EHLO ") {
            fake.ehlo.lock().expect("EHLO list").push(rest(&cmd, 5).trim().to_string());
            from.clear();
            rcpt.clear();
            "250-fake.test\r\n250 8BITMIME\r\n".into()
        } else if upper.starts_with("HELO ") {
            fake.ehlo.lock().expect("EHLO list").push(rest(&cmd, 5).trim().to_string());
            from.clear();
            rcpt.clear();
            "250 fake.test\r\n".into()
        } else if upper.starts_with("MAIL FROM:") {
            from = angle(rest(&cmd, 10));
            rcpt.clear();
            "250 2.1.0 sender ok\r\n".into()
        } else if upper.starts_with("RCPT TO:") {
            if refuse_rcpt {
                "550 5.1.1 recipient refused by the fake server\r\n".into()
            } else {
                rcpt.push(angle(rest(&cmd, 8)));
                "250 2.1.5 recipient ok\r\n".into()
            }
        } else if upper == "DATA" {
            if rcpt.is_empty() {
                "503 5.5.1 no recipients\r\n".into()
            } else {
                if w.write_all(b"354 end data with a line holding one dot\r\n").await.is_err() {
                    return;
                }
                let mut data = String::new();
                loop {
                    let mut l = String::new();
                    match lines.read_line(&mut l).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let l = l.trim_end_matches(['\r', '\n']);
                    if l == "." {
                        break;
                    }
                    // A line that starts with a dot has one dot added by the sender.
                    data.push_str(l.strip_prefix('.').unwrap_or(l));
                    data.push('\n');
                }
                fake.mails.lock().expect("mail list").push(Mail {
                    from: from.clone(),
                    rcpt: rcpt.clone(),
                    data,
                });
                from.clear();
                rcpt.clear();
                "250 2.0.0 queued\r\n".into()
            }
        } else if upper == "RSET" {
            from.clear();
            rcpt.clear();
            "250 2.0.0 reset\r\n".into()
        } else if upper == "NOOP" {
            "250 2.0.0 ok\r\n".into()
        } else if upper == "QUIT" {
            let _ = w.write_all(b"221 2.0.0 bye\r\n").await;
            return;
        } else {
            "502 5.5.2 command not implemented\r\n".into()
        };
        if w.write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// The token in the portal link of a mail. The link has the portal address, then `#pw=`, then 64
/// hex characters.
fn link_token(body: &str) -> String {
    let prefix = format!("{}/#pw=", base());
    let start = body
        .find(&prefix)
        .unwrap_or_else(|| panic!("no portal link in the mail: {body}"));
    body[start + prefix.len()..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect()
}

#[tokio::test]
#[ignore]
async fn mail_settings_and_test_send() {
    if !enabled() {
        return;
    }
    let client = Client::new();
    let admin = admin_token();
    let (s, start) = call(&client, Method::GET, "/settings/mail", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "GET settings at start: {start}");

    let fake = FakeSmtp::start(false).await;
    let (s, v) = call(&client, Method::PUT, "/settings/mail", Some(&admin), Some(smtp_settings(&fake))).await;
    assert_eq!(s, StatusCode::OK, "PUT settings: {v}");
    assert_eq!(v["mode"], "smtp");

    let (s, v) = call(&client, Method::GET, "/settings/mail", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "GET settings: {v}");
    assert_eq!(v["mode"], "smtp", "GET mode");
    assert_eq!(v["host"], fake.host, "GET host");
    assert_eq!(v["port"], fake.port, "GET port");

    // An unknown mode is refused, and the settings stay as they were.
    let (s, v) = call(
        &client,
        Method::PUT,
        "/settings/mail",
        Some(&admin),
        Some(json!({ "mode": "carrier_pigeon" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "unknown mode: {v}");
    assert_eq!(err_code(&v), "bad_request", "unknown mode code");

    // An editor may not read or change the mail settings.
    let (_id, editor_email, editor_pw) = make_editor(&client, &admin, "mail-editor").await;
    let editor = sign_in(&client, &editor_email, &editor_pw).await.expect("editor sign-in");
    let (s, v) = call(&client, Method::GET, "/settings/mail", Some(&editor), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "editor GET: {v}");
    assert_eq!(err_code(&v), "forbidden", "editor GET code");
    let (s, v) = call(&client, Method::PUT, "/settings/mail", Some(&editor), Some(json!({ "host": "x" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "editor PUT: {v}");
    assert_eq!(err_code(&v), "forbidden", "editor PUT code");

    // The test send goes to the admin's own address.
    let (s, me) = call(&client, Method::GET, "/me", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "GET /me: {me}");
    let admin_email = me["user"]["email"].as_str().expect("admin email").to_string();
    let mark = fake.mail_count();
    let (s, v) = call(&client, Method::POST, "/settings/mail/test", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "test send: {v}");
    assert_eq!(v["to"], admin_email, "test send answer names the admin");
    let mail = fake.wait_for(&admin_email, mark).await;
    let body = mail.body();
    assert!(
        body.contains("This is a test message from Foundry PDM. Mail is working."),
        "test text missing: {body}"
    );
    assert_eq!(mail.from, FROM, "sender address");
    let names = fake.ehlo_names();
    assert!(!names.is_empty() && !names[0].is_empty(), "no EHLO name recorded");

    restore_mail(&client, &admin, &start).await;
}

#[tokio::test]
#[ignore]
async fn invite_and_password_links_by_mail() {
    if !enabled() {
        return;
    }
    let client = Client::new();
    let admin = admin_token();
    let (_, start) = call(&client, Method::GET, "/settings/mail", Some(&admin), None).await;
    let fake = FakeSmtp::start(false).await;
    let (s, v) = call(&client, Method::PUT, "/settings/mail", Some(&admin), Some(smtp_settings(&fake))).await;
    assert_eq!(s, StatusCode::OK, "PUT settings: {v}");

    // Check 3: the invitation.
    let email = format!("mail-invite-{}@example.test", uuid::Uuid::new_v4());
    let mark = fake.mail_count();
    let (s, v) = call(
        &client,
        Method::POST,
        "/users/invite",
        Some(&admin),
        Some(json!({ "email": email, "display_name": "Invited by mail" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "invite: {v}");
    assert_eq!(v["emailed"], true, "invite emailed");
    let mail = fake.wait_for(&email, mark).await;
    let body = mail.body();
    assert!(body.contains(&format!("{}/#pw=", base())), "invite holds no portal link: {body}");
    assert!(!body.to_ascii_lowercase().contains("password:"), "invite holds a password field");
    let token = link_token(&body);
    assert_eq!(token.len(), 64, "link token length");
    assert!(
        sign_in(&client, &email, "not-chosen-yet").await.is_none(),
        "an invited user signs in before a password is set"
    );

    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link/check",
        None,
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "link check: {v}");
    assert_eq!(v["email"], email, "link check email");
    assert_eq!(v["purpose"], "invite", "link check purpose");
    let pw1 = format!("pw-{}", uuid::Uuid::new_v4());
    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link",
        None,
        Some(json!({ "token": token, "password": pw1 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "use invite link: {v}");
    assert!(sign_in(&client, &email, &pw1).await.is_some(), "sign-in with the invite password");

    // A used link is refused.
    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link",
        None,
        Some(json!({ "token": token, "password": "another-pw" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "used link: {v}");
    assert_eq!(err_code(&v), "link_unusable", "used link code");

    // The user id, for the password link calls.
    let (s, list) = call(&client, Method::GET, "/users", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "GET /users: {list}");
    let user_id = list["users"]
        .as_array()
        .expect("users array")
        .iter()
        .find(|u| u["email"] == email)
        .and_then(|u| u["id"].as_str())
        .expect("invited user in the list")
        .to_string();

    // Check 4: an admin's password link, mailed.
    let mark = fake.mail_count();
    let (s, v) = call(
        &client,
        Method::POST,
        &format!("/users/{user_id}/password-link"),
        Some(&admin),
        Some(json!({ "send": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "password link: {v}");
    assert_eq!(v["emailed"], true, "password link emailed");
    assert_eq!(v["purpose"], "reset", "a user with a password gets a reset link");
    let mail = fake.wait_for(&email, mark).await;
    let token2 = link_token(&mail.body());
    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link/check",
        None,
        Some(json!({ "token": token2 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "reset link check: {v}");
    assert_eq!(v["purpose"], "reset", "reset link purpose");
    let pw2 = format!("pw2-{}", uuid::Uuid::new_v4());
    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link",
        None,
        Some(json!({ "token": token2, "password": pw2 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "use reset link: {v}");
    assert!(sign_in(&client, &email, &pw2).await.is_some(), "sign-in with the new password");
    assert!(sign_in(&client, &email, &pw1).await.is_none(), "the old password still signs in");

    // Check 5: a forged Host header does not change the portal address in the mail.
    let mark = fake.mail_count();
    let r = client
        .post(format!("{}/users/{user_id}/password-link", base()))
        .bearer_auth(&admin)
        .header("Host", "forged.example.test")
        .json(&json!({ "send": true }))
        .send()
        .await
        .expect("POST password-link with a forged Host");
    let s = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    assert_eq!(s, StatusCode::OK, "password link with a forged Host: {v}");
    let mail = fake.wait_for(&email, mark).await;
    let body = mail.body();
    assert!(!body.contains("forged.example.test"), "the forged Host is in the mail: {body}");
    assert!(body.contains(&format!("{}/#pw=", base())), "the mail has no portal link: {body}");

    restore_mail(&client, &admin, &start).await;
}

#[tokio::test]
#[ignore]
async fn refused_recipient_is_reported() {
    if !enabled() {
        return;
    }
    let client = Client::new();
    let admin = admin_token();
    let (_, start) = call(&client, Method::GET, "/settings/mail", Some(&admin), None).await;
    let refusing = FakeSmtp::start(true).await;
    let (s, v) = call(&client, Method::PUT, "/settings/mail", Some(&admin), Some(smtp_settings(&refusing))).await;
    assert_eq!(s, StatusCode::OK, "PUT settings: {v}");

    // Check 6a: the test send reports the refusal, and no message arrives.
    let (s, v) = call(&client, Method::POST, "/settings/mail/test", Some(&admin), None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "test send to a refused recipient: {v}");
    assert_eq!(err_code(&v), "internal", "test send code");
    assert!(err_message(&v).contains("smtp send"), "test send message: {v}");
    assert!(err_message(&v).contains("550"), "test send message has no 550: {v}");
    assert_eq!(refusing.mail_count(), 0, "a refused message was recorded");

    // Check 6b: the invitation creates the user, then reports that the mail failed.
    let email = format!("mail-refused-{}@example.test", uuid::Uuid::new_v4());
    let (s, v) = call(
        &client,
        Method::POST,
        "/users/invite",
        Some(&admin),
        Some(json!({ "email": email, "display_name": "Refused invite" })),
    )
    .await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "invite to a refused recipient: {v}");
    assert_eq!(err_code(&v), "internal", "invite code");
    assert!(
        err_message(&v).contains("user created but the invite email failed"),
        "invite message: {v}"
    );
    assert_eq!(refusing.mail_count(), 0, "a refused invite was recorded");

    // The user exists with no password, so a sign-in is refused.
    let (s, list) = call(&client, Method::GET, "/users", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "GET /users: {list}");
    let user_id = list["users"]
        .as_array()
        .expect("users array")
        .iter()
        .find(|u| u["email"] == email)
        .and_then(|u| u["id"].as_str())
        .expect("the invited user exists after the failed mail")
        .to_string();
    assert!(sign_in(&client, &email, "not-chosen-yet").await.is_none(), "sign-in without a password");

    // The admin makes a new link with send false. It is returned, not mailed, and it works.
    let (s, v) = call(
        &client,
        Method::POST,
        &format!("/users/{user_id}/password-link"),
        Some(&admin),
        Some(json!({ "send": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "unsent link: {v}");
    assert_eq!(v["emailed"], false, "unsent link is not emailed");
    assert_eq!(v["purpose"], "invite", "a user with no password gets an invitation link");
    let link = v["link"].as_str().expect("link in the answer");
    let token = link.rsplit("#pw=").next().expect("token after #pw=").to_string();
    let pw = format!("pw-{}", uuid::Uuid::new_v4());
    let (s, v) = call(
        &client,
        Method::POST,
        "/auth/password-link",
        None,
        Some(json!({ "token": token, "password": pw })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "use the unsent link: {v}");
    assert!(sign_in(&client, &email, &pw).await.is_some(), "sign-in after the unsent link");

    restore_mail(&client, &admin, &start).await;
}
