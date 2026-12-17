//! End-to-end checks of the first-run setup: `GET /setup/status` and `POST /setup`
//! (card:64 — the browser makes the organization and the first admin, no CLI).
//!
//! The checks need a server on an empty database, which no shared stack can be: each scenario
//! here starts its own `pdm-server` on a database it creates and drops, waits for it to answer
//! `/healthz`, and reads the one-time setup code out of its log, as the person at the keyboard
//! would (`docker compose logs pdm`).
//!
//! The steps:
//!
//! - a guarded server (the default) offers the setup page, refuses a wrong or missing code and
//!   a weak password, then makes the organization, the admin (also the host admin) and the
//!   optional first project, and signs the new admin in;
//! - the setup locks itself: a second run is refused and the status says it is not needed;
//! - the new admin can sign in at `/auth/login` and read `/me`;
//! - with `PDM_SETUP_CODE=off` the page is open: no code, and the setup works without one.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_TEST_DATABASE_URL  a PostgreSQL the test may create and drop databases on
//!
//!   cargo test -p pdm-server --test e2e_first_run_setup -- --ignored

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var("PDM_E2E").ok().as_deref() == Some("1")
}

fn pg_url() -> Option<String> {
    std::env::var("PDM_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// A free port on the loopback interface: bind one, note it, let it go.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    l.local_addr().expect("the port").port()
}

/// A server started by the test on a database of its own.
struct TestServer {
    child: tokio::process::Child,
    base: String,
    log: Arc<Mutex<Vec<String>>>,
    admin_url: String,
    db: String,
    dir: std::path::PathBuf,
}

impl TestServer {
    /// Start the server on a fresh database, and wait until it answers `/healthz`.
    async fn start(name: &str, admin_url: &str, extra_env: &[(&str, &str)]) -> TestServer {
        // A database name is a SQL identifier: no hyphens.
        let db = format!(
            "{}_{}",
            name.replace('-', "_"),
            uuid::Uuid::new_v4().simple()
        );
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(admin_url)
            .await
            .expect("connect to the test PostgreSQL");
        sqlx::query(&format!("CREATE DATABASE {db}"))
            .execute(&admin)
            .await
            .unwrap_or_else(|e| panic!("create database {db}: {e}"));
        drop(admin);

        let dir = std::env::temp_dir().join(format!("pdm-first-run-{db}"));
        std::fs::create_dir_all(&dir).expect("the blob dir");
        let port = free_port();
        let base = format!("http://127.0.0.1:{port}");
        // The database part of the admin URL, with the new database name.
        let (scheme_host, _) = split_last_slash(admin_url);
        let server_db_url = format!("{scheme_host}/{db}");

        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_pdm-server"));
        cmd.arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .env("PDM_DATABASE_URL", &server_db_url)
            .env("PDM_STORAGE_LOCAL", &dir)
            .env("PDM_WORKER", "0")
            .env("PDM_UPDATE_CHECK", "0")
            .env("PDM_CLI_UPDATE", "0")
            .env("PDM_WEB_UPDATE", "0")
            .env("PDM_DUTCHMAN_UPDATE", "0")
            .env("PDM_CRAFT_UPDATE", "0")
            .env("RUST_LOG", "info")
            // The server's log (with the setup code) goes to stdout: tracing's default writer.
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn pdm-server");
        let stdout = child.stdout.take().expect("the server's stdout");

        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut v) = sink.lock() {
                    v.push(line);
                }
            }
        });

        let server = TestServer {
            child,
            base,
            log,
            admin_url: admin_url.to_string(),
            db,
            dir,
        };
        server.wait_healthy().await;
        server
    }

    /// Poll `/healthz` until the server answers, or give up after a minute.
    async fn wait_healthy(&self) {
        let c = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(r) = c.get(format!("{}/healthz", self.base)).send().await
                && r.status().is_success()
            {
                return;
            }
            if Instant::now() > deadline {
                panic!("the server did not become healthy on {}", self.base);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// The one-time setup code from the log, the way the person at the keyboard reads it.
    async fn wait_setup_code(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(code) = self
                .log
                .lock()
                .expect("the log")
                .iter()
                .find_map(|l| {
                    l.contains("setup page at / — ").then(|| {
                        l.split("setup page at / — ")
                            .nth(1)
                            .and_then(|rest| rest.split_whitespace().next())
                            .unwrap_or("")
                            .to_string()
                    })
                })
                .filter(|c| !c.is_empty())
            {
                return code;
            }
            if Instant::now() > deadline {
                let lines = self.log.lock().expect("the log").join("\n");
                panic!("the server did not print a setup code. Its log:\n{lines}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Stop the server, drop its database and remove its blob dir.
    async fn stop(mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        if let Ok(admin) = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.admin_url)
            .await
        {
            let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.db))
                .execute(&admin)
                .await;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Split a PostgreSQL URL into everything before the last "/" and the database name after it.
fn split_last_slash(url: &str) -> (String, String) {
    match url.rfind('/') {
        Some(i) => (url[..i].to_string(), url[i + 1..].to_string()),
        None => (url.to_string(), String::new()),
    }
}

async fn get_json(c: &Client, base: &str, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut r = c.get(format!("{base}{path}"));
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    let resp = r.send().await.expect("GET");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn post_json(
    c: &Client,
    base: &str,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut r = c.post(format!("{base}{path}")).json(&body);
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    let resp = r.send().await.expect("POST");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn msg(body: &Value) -> String {
    body["error"]["message"].as_str().unwrap_or("").to_string()
}

/// An object with the fields of `extra` added to (or over) `base`.
fn with(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

/// The guarded server: the default. The code is demanded, checked, and spent.
#[tokio::test]
#[ignore = "starts its own server on a database of its own; needs PDM_TEST_DATABASE_URL"]
async fn e2e_first_run_setup_is_guarded_by_a_code() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let Some(admin_url) = pg_url() else {
        eprintln!("PDM_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let server = TestServer::start("first-run-guarded", &admin_url, &[]).await;
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let code = server.wait_setup_code().await;
    assert!(!code.is_empty());

    // The setup page is open and asks for the code.
    let (s, d) = get_json(&c, &server.base, "/setup/status", None).await;
    assert_eq!(s, StatusCode::OK, "{}", msg(&d));
    assert_eq!(d["setup_needed"], Value::Bool(true), "{d}");
    assert_eq!(d["code_required"], Value::Bool(true), "{d}");
    assert_eq!(d["password_min_length"], 4, "{d}");

    // A wrong or missing code is refused, before any password work.
    let body = json!({ "org": "Acme", "name": "Sam Lee", "email": "sam@acme.test", "password": "s3kr3t!" });
    let (s, d) = post_json(&c, &server.base, "/setup", body.clone(), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "no code: {s} {d}");
    let (s, d) = post_json(
        &c,
        &server.base,
        "/setup",
        with(body.clone(), json!({ "code": "NOPE-0000-NOPE" })),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "wrong code: {s} {d}");

    // A weak password is refused even with the right code.
    let weak = with(body.clone(), json!({ "code": code, "password": "abc" }));
    let (s, d) = post_json(&c, &server.base, "/setup", weak, None).await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "weak password: {s} {d}"
    );

    // The setup itself: organization, admin (also the host admin), first project, signed in.
    let good = with(
        body,
        json!({
            "code": code,
            "project": "First Project",
        }),
    );
    let (s, d) = post_json(&c, &server.base, "/setup", good, None).await;
    assert_eq!(s, StatusCode::OK, "setup: {s} {}", msg(&d));
    let token = d["token"].as_str().expect("the sign-in token").to_string();
    assert_eq!(d["user"]["role"], "admin", "{d}");
    assert_eq!(d["user"]["is_host_admin"], Value::Bool(true), "{d}");
    assert_eq!(d["org"]["name"], "Acme", "{d}");
    assert_eq!(d["project"]["name"], "First Project", "{d}");

    // The setup locks itself: the status says it is not needed, and a second run is refused.
    let (s, d) = get_json(&c, &server.base, "/setup/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d["setup_needed"], Value::Bool(false), "{d}");
    let (s, d) = post_json(&c, &server.base, "/setup", json!({ "org": "Other", "name": "X", "email": "x@other.test", "password": "s3kr3t!", "code": code }), None).await;
    assert_eq!(s, StatusCode::CONFLICT, "second setup: {s} {d}");

    // The new admin is signed in and can sign in again at /auth/login.
    let (s, d) = get_json(&c, &server.base, "/me", Some(&token)).await;
    assert_eq!(s, StatusCode::OK, "/me: {s} {d}");
    assert_eq!(d["user"]["role"], "admin", "{d}");
    let (s, d) = post_json(
        &c,
        &server.base,
        "/auth/login",
        json!({ "username": "sam@acme.test", "password": "s3kr3t!" }),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login: {s} {d}");
    assert!(
        d["token"].as_str().is_some_and(|t| t.starts_with("pdm_")),
        "{d}"
    );

    // The first project is there.
    let (s, d) = get_json(&c, &server.base, "/projects", Some(&token)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d["projects"].as_array().map(|a| a.len()), Some(1), "{d}");
    assert_eq!(d["projects"][0]["name"], "First Project", "{d}");

    server.stop().await;
}

/// `PDM_SETUP_CODE=off` opens the page: no code, and the setup works without one.
#[tokio::test]
#[ignore = "starts its own server on a database of its own; needs PDM_TEST_DATABASE_URL"]
async fn e2e_first_run_setup_can_be_open() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let Some(admin_url) = pg_url() else {
        eprintln!("PDM_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let server =
        TestServer::start("first-run-open", &admin_url, &[("PDM_SETUP_CODE", "off")]).await;
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");

    let (s, d) = get_json(&c, &server.base, "/setup/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d["setup_needed"], Value::Bool(true), "{d}");
    assert_eq!(
        d["code_required"],
        Value::Bool(false),
        "off opens the page: {d}"
    );

    // No code in the body, and it still works.
    let (s, d) = post_json(
        &c,
        &server.base,
        "/setup",
        json!({ "org": "Open Org", "name": "Jo", "email": "jo@open.test", "password": "hunter2!" }),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "open setup: {s} {}", msg(&d));
    assert_eq!(d["user"]["role"], "admin", "{d}");
    assert!(d["project"].is_null(), "no project was asked for: {d}");

    server.stop().await;
}
