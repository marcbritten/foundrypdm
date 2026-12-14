//! End-to-end check of who sees what on `GET /system-info` and the CAD CLI, Dutchman and web
//! editor cards: what describes the whole server (infrastructure, uptime, server-wide counts,
//! host paths, the GPU survey) only for host admins; the build, CLI version, GPU policy and the
//! caller's own organization's counts for everyone.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       a host admin (on a new server: its first admin)
//!   PDM_E2E_OTHER_ORG_TOKEN   an admin of a second organization (optional)
//!
//! Run against a disposable server, never one people use: it creates users.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c
        .request(method, format!("{}{path}", base()))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A new user of the host admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-system-info" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

const SERVER_WIDE: [&str; 3] = ["postgres", "storage", "uptime_seconds"];

#[tokio::test]
#[ignore]
async fn e2e_system_info_server_wide_parts_for_host_admins_only() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let key = uuid::Uuid::new_v4().simple().to_string();

    // The host admin sees everything.
    let host = admin_token();
    let (s, v) = send(&c, Method::GET, "/system-info", &host, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["host_details"], json!(true), "{v}");
    for k in SERVER_WIDE {
        assert!(!v[k].is_null(), "host admin gets {k}: {v}");
    }
    assert!(v["counts"]["organizations"].is_i64() && v["counts"]["users"].is_i64());
    assert!(v["solidcraft_cli"]["path"].is_string());
    assert!(
        v["gpu"].get("survey").is_some(),
        "host admin gets the survey field"
    );
    for (path, field) in [
        ("/settings/cad-cli", "path"),
        ("/settings/dutchman", "path"),
    ] {
        let (s, v) = send(&c, Method::GET, path, &host, None).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(v[field].is_string(), "host admin gets {path} {field}: {v}");
    }

    // Where the bundled tools come from: every settings endpoint reports its release repo.
    for path in ["/settings/cad-cli", "/settings/dutchman", "/settings/solidcraft-web"] {
        let (s, v) = send(&c, Method::GET, path, &host, None).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(v["repo"].is_string(), "host admin gets {path} repo: {v}");
        assert!(v["source"].is_string(), "host admin gets {path} source: {v}");
    }
    let (s, v) = send(&c, Method::GET, "/settings/artcraft", &host, None).await;
    assert_eq!(s, StatusCode::OK);
    let editors = v["editors"].as_array().expect("artcraft editors");
    assert!(!editors.is_empty());
    for e in editors {
        assert!(e["repo"].is_string(), "host admin gets artcraft editor repo: {e}");
        assert!(e["source"].is_string(), "host admin gets artcraft editor source: {e}");
    }

    // Everyone else: the build, CLI version, GPU policy and own-org counts; nothing server-wide.
    let mut others = vec![
        ("viewer", user_with_role(&c, &key, "viewer").await),
        ("org admin", user_with_role(&c, &key, "admin").await),
    ];
    match std::env::var("PDM_E2E_OTHER_ORG_TOKEN") {
        Ok(t) => others.push(("another organization's admin", t)),
        Err(_) => eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; cross-organization part skipped"),
    }
    for (who, token) in &others {
        let (s, v) = send(&c, Method::GET, "/system-info", token, None).await;
        assert_eq!(s, StatusCode::OK, "{who}");
        assert_eq!(v["host_details"], json!(false), "{who}: {v}");
        for k in SERVER_WIDE {
            assert!(v.get(k).is_none(), "{who} must not get {k}: {v}");
        }
        assert!(v["counts"].get("organizations").is_none(), "{who}: {v}");
        assert!(v["counts"].get("users").is_none(), "{who}: {v}");
        assert!(
            v["counts"]["projects"].is_i64(),
            "{who} keeps own-org counts"
        );
        assert!(v["solidcraft_cli"].get("path").is_none(), "{who}: {v}");
        assert!(v["solidcraft_cli"].get("present").is_some(), "{who}: {v}");
        assert!(v["gpu"].get("survey").is_none(), "{who}: {v}");
        assert!(v["gpu"]["policy"].is_string(), "{who} keeps the GPU policy");
        assert!(v["pdm"]["version"].is_string(), "{who} keeps the build");
        assert!(v["pdm"].get("releases_url").is_none(), "{who}: {v}");
        for (path, field) in [
            ("/settings/cad-cli", "path"),
            ("/settings/dutchman", "path"),
            ("/settings/solidcraft-web", "dir"),
        ] {
            let (s, v) = send(&c, Method::GET, path, token, None).await;
            assert_eq!(s, StatusCode::OK, "{who} {path}");
            assert!(v[field].is_null(), "{who} must not get {path} {field}: {v}");
            // No release lookup on GitHub for them.
            assert!(v["latest"].is_null(), "{who} {path} latest: {v}");
            if path == "/settings/dutchman" {
                let channels = v["channels"].as_array().expect("channels");
                assert_eq!(
                    channels.len(),
                    1,
                    "{who} gets only the current channel: {v}"
                );
                assert_eq!(channels[0]["value"], v["settings"]["channel"]);
            }
        }
        // The release repos are public, so everyone sees where the bundled tools come from.
        for path in ["/settings/cad-cli", "/settings/dutchman", "/settings/solidcraft-web"] {
            let (s, v) = send(&c, Method::GET, path, token, None).await;
            assert_eq!(s, StatusCode::OK, "{who} {path}");
            assert!(v["repo"].is_string(), "{who} sees {path} repo: {v}");
        }
        let (s, v) = send(&c, Method::GET, "/settings/artcraft", token, None).await;
        assert_eq!(s, StatusCode::OK, "{who} /settings/artcraft");
        let editors = v["editors"].as_array().expect("artcraft editors");
        assert!(!editors.is_empty());
        for e in editors {
            assert!(e["repo"].is_string(), "{who} sees artcraft editor repo: {e}");
        }
    }
}

/// The tool install settings (Settings › System › per bundled tool): an org
/// admin cannot change them (403, naming the host admin); a host admin can,
/// and the settings endpoints reflect it. A repo that is not an owner/repo is
/// refused before anything is saved. The migration that moved the Dutchman
/// channel into its record is covered by the pdm-db unit tests.
#[tokio::test]
#[ignore]
async fn e2e_system_info_tool_settings() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let key = uuid::Uuid::new_v4().simple().to_string();
    let host = admin_token();
    let org_admin = user_with_role(&c, &key, "admin").await;

    // The answer carries the settings block for everyone.
    for (who, token) in [("host admin", host.clone()), ("org admin", org_admin.clone())] {
        let (s, v) = send(&c, Method::GET, "/settings/dutchman", &token, None).await;
        assert_eq!(s, StatusCode::OK, "{who}");
        assert_eq!(v["tool"], json!("dutchman"), "{who}: {v}");
        assert!(v["enabled"].is_boolean(), "{who} enabled: {v}");
        assert!(v["repo"].is_string(), "{who} repo: {v}");
        assert!(v["version"].is_string(), "{who} version: {v}");
        assert!(v["locked_by_env"]["repo"].is_null(), "{who} locked_by_env: {v}");
    }

    // An org admin cannot change them.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &org_admin,
        Some(json!({ "version": "nightly" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "org admin PUT: {v}");
    assert!(v.to_string().contains("host admin"), "names who can: {v}");
    let (s, _) = send(
        &c,
        Method::GET,
        "/settings/tools/dutchman/versions",
        &org_admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "org admin versions: {s}");

    // A host admin can: the version changes, the answer reflects it, and it goes back.
    let (s, v) = send(
        &c,
        Method::GET,
        "/settings/dutchman",
        &host,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let old_version = v["version"].as_str().expect("version").to_string();
    let new_version = if old_version == "nightly" { "latest" } else { "nightly" };
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "version": new_version })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "host admin PUT: {v}");
    assert_eq!(v["setting"]["version"], json!(new_version), "{v}");
    let (s, v) = send(&c, Method::GET, "/settings/dutchman", &host, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["version"], json!(new_version), "the answer reflects it: {v}");
    // The Install switch too: off, then on again.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "install off: {v}");
    assert_eq!(v["setting"]["enabled"], json!(false));
    let (s, v) = send(&c, Method::GET, "/settings/dutchman", &org_admin, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["enabled"], json!(false), "everyone reads the new state: {v}");
    // The old update-now endpoint refuses a tool that is off: it must not
    // download it (the refusal happens before any download is attempted).
    let (s, v) = send(
        &c,
        Method::POST,
        "/settings/dutchman/update",
        &host,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "update with Install off: {v}");
    assert!(
        v.to_string().contains("turned off"),
        "the refusal names why: {v}"
    );
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "install on: {v}");
    // The version goes back to what it was.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "version": old_version })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // A repo that is not an owner/repo is refused (no GitHub call needed).
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "repo": "https://github.com/some/repo" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "bad repo: {v}");
    assert!(v.to_string().contains("owner/repo"), "names the shape: {v}");
    // An unknown tool is refused.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/nope",
        &host,
        Some(json!({ "version": "latest" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "unknown tool: {v}");
}

/// With Dutchman turned off in Settings › System, the Onshape bundle import
/// answers a clear 4xx (and no job is queued, so nothing is downloaded);
/// with it on, the same request moves on to the next check (the Onshape
/// keys), proving the refusal is the tool's state and not the request.
#[tokio::test]
#[ignore]
async fn e2e_system_info_onshape_import_refuses_when_dutchman_off() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let key = uuid::Uuid::new_v4().simple().to_string();
    let host = admin_token();
    let editor = user_with_role(&c, &key, "editor").await;

    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &editor,
        Some(json!({ "name": format!("onshape-off-{key}") })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create project: {v}");
    let project = v["project"]["id"].as_str().or(v["id"].as_str()).expect("project id").to_string();
    let import = format!("/projects/{project}/onshape-import");
    let url = json!({ "url": "https://cad.onshape.com/documents/doc1/w/ws1/e/el1" });

    // Turn Dutchman off: the import answers a clear 4xx.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "install off: {v}");
    let (s, v) = send(&c, Method::POST, &import, &editor, Some(url.clone())).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "import with Dutchman off: {v}");
    assert!(
        v.to_string().contains("turned off"),
        "clear message: {v}"
    );

    // Turn it back on: the same request moves on (the Onshape keys are not
    // configured on a fresh stack), so the refusal was the tool's state.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/tools/dutchman",
        &host,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "install on: {v}");
    let (s, v) = send(&c, Method::POST, &import, &editor, Some(url)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "import with Dutchman on: {v}");
    assert!(
        !v.to_string().contains("turned off"),
        "the tool check passed: {v}"
    );
}
