//! End-to-end check of `PDM_HARD_DELETE_ROLE`: the role that may hard-delete a project or an item.
//!
//! The test reads the setting from `GET /me` (`hard_delete_role`, `editor` or `admin`). It makes
//! an editor, signs that editor in, and makes a project with one item as the admin.
//!   editor: the editor deletes the item and then the project (2xx).
//!   admin:  the editor gets 403 on both, and the admin then deletes both (2xx).
//!
//! Requires a live server:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//!   cargo test -p pdm-server --test e2e_hard_delete_role -- --ignored

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Send a request with a bearer token; returns the status and the JSON body (`Null` if none).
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
    let body = r.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
#[ignore]
async fn e2e_hard_delete_role_decides_who_may_delete() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();

    // The role the server reads for hard deletes.
    let (s, me) = send(&c, Method::GET, "/me", &admin, None).await;
    assert!(s.is_success(), "GET /me: {s}");
    let role = me["hard_delete_role"]
        .as_str()
        .expect("GET /me has hard_delete_role")
        .to_string();
    assert!(
        role == "editor" || role == "admin",
        "hard_delete_role is editor or admin: {role}"
    );

    // An editor with a password, signed in through the web sign-in.
    let key = uuid::Uuid::new_v4();
    let email = format!("hard-delete-{key}@test.invalid");
    let password = format!("hd-pass-{key}");
    let (s, v) = send(
        &c,
        Method::POST,
        "/users",
        &admin,
        Some(json!({ "email": email, "role": "editor", "password": password })),
    )
    .await;
    assert!(s.is_success(), "create editor: {s} {v}");
    let r = c
        .post(format!("{}/auth/login", base()))
        .json(&json!({ "username": email, "password": password }))
        .send()
        .await
        .expect("POST /auth/login");
    let s = r.status();
    let login: Value = r.json().await.unwrap_or(Value::Null);
    assert!(s.is_success(), "editor sign-in: {s} {login}");
    let editor = login["token"].as_str().expect("editor token").to_string();

    // A project with one item, made by the admin.
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &admin,
        Some(json!({ "name": format!("e2e-hard-delete-{key}"), "description": "" })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &admin,
        Some(json!({ "description": "hard delete test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();

    if role == "editor" {
        let (s, reply) = send(&c, Method::DELETE, &format!("/items/{item}"), &editor, None).await;
        assert!(s.is_success(), "editor deletes the item: {s} {reply}");
        let (s, reply) = send(&c, Method::DELETE, &format!("/projects/{project}"), &editor, None).await;
        assert!(s.is_success(), "editor deletes the project: {s} {reply}");
    } else {
        let (s, reply) = send(&c, Method::DELETE, &format!("/items/{item}"), &editor, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "editor refused the item delete: {reply}");
        let (s, reply) = send(&c, Method::DELETE, &format!("/projects/{project}"), &editor, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "editor refused the project delete: {reply}");

        let (s, reply) = send(&c, Method::DELETE, &format!("/items/{item}"), &admin, None).await;
        assert!(s.is_success(), "admin deletes the item: {s} {reply}");
        let (s, reply) = send(&c, Method::DELETE, &format!("/projects/{project}"), &admin, None).await;
        assert!(s.is_success(), "admin deletes the project: {s} {reply}");
    }
}
