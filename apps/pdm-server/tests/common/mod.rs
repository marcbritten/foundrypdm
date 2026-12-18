//! Helpers for the live sweep tests (`e2e_role_sweep`, `e2e_outside_sweep`).
//!
//! The sweeps read the route table and the two policy tables from the source at compile time,
//! the same way `roles::registered_routes` and the tests in `outside.rs` do. This module is not a
//! test target. Each sweep test file loads it with `mod common;`.
#![allow(dead_code)]

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const ROUTES_RS: &str = include_str!("../../../../crates/pdm-api/src/routes.rs");
const BRANDING_RS: &str = include_str!("../../../../crates/pdm-api/src/branding.rs");
const SCIM_RS: &str = include_str!("../../../../crates/pdm-api/src/scim.rs");
const MENU_RS: &str = include_str!("../../../../crates/pdm-api/src/menu.rs");
const READING_FONT_RS: &str = include_str!("../../../../crates/pdm-api/src/reading_font.rs");
const UNITS_RS: &str = include_str!("../../../../crates/pdm-api/src/units.rs");
const ROLES_RS: &str = include_str!("../../../../crates/pdm-api/src/roles.rs");
const OUTSIDE_RS: &str = include_str!("../../../../crates/pdm-api/src/outside.rs");
const AUTH_RS: &str = include_str!("../../../../crates/pdm-api/src/auth.rs");

// ---- Server access ----------------------------------------------------------------------------

pub fn enabled() -> bool {
    std::env::var("PDM_E2E").ok().as_deref() == Some("1")
}

pub fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

pub fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

pub fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

pub fn method(name: &str) -> Method {
    Method::from_bytes(name.as_bytes()).expect("a method name")
}

/// Send a request. Returns the status and the body as text.
pub async fn raw(
    c: &Client,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut req = c.request(method, format!("{}{path}", base())).bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    (status, r.text().await.unwrap_or_default())
}

/// Send a request. Returns the status and the JSON body (`Null` when there is none or it is not JSON).
pub async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, text) = raw(c, method, path, token, body).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// The refusal text of an error body (`error.message`), or "".
pub fn error_message(body: &Value) -> String {
    body["error"]["message"].as_str().unwrap_or("").to_string()
}

pub async fn upload(c: &Client, token: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .expect("PUT /blobs");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// An API token for a user, made by the admin: the token text.
pub async fn token_for(c: &Client, user_id: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{user_id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-sweep" })),
    )
    .await;
    assert!(s.is_success(), "token for {user_id}: {s} {v}");
    v["token"].as_str().expect("token").to_string()
}

/// A new staff user of the admin's organization with `role`: (user id, token).
pub async fn user_with_role(c: &Client, key: &str, role: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let token = token_for(c, &id).await;
    (id, token)
}

/// A new outside account (viewer role, kind outside) of the admin's organization: (user id, token).
pub async fn outside_user(c: &Client, key: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({
            "email": format!("outside-{key}@test.invalid"),
            "display_name": format!("Outside {key}"),
            "role": "viewer",
            "kind": "outside",
        })),
    )
    .await;
    assert!(s.is_success(), "create outside account: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let token = token_for(c, &id).await;
    (id, token)
}

/// A new item in `project` with one checked-in version, made by `token`: (item id, version id).
pub async fn item_with_version(
    c: &Client,
    token: &str,
    project: &str,
    description: &str,
) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": description })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let (s, blob) = upload(c, token, format!("sweep test {item}").into_bytes()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({ "sha256": blob["blob"]["sha256"], "filename": format!("part-{item}.step") })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
    let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    let version = detail["versions"][0]["id"].as_str().expect("version id").to_string();
    (item, version)
}

// ---- Route table, read from the source --------------------------------------------------------

/// Every (method, route pattern) the API serves: `api_router`, the branding routes and the SCIM
/// routes, as `roles::registered_routes` reads them.
pub fn registered_routes() -> Vec<(String, String)> {
    let mut out = routes_in(ROUTES_RS, "pub fn api_router()");
    out.extend(routes_in(BRANDING_RS, "pub fn router()"));
    out.extend(routes_in(SCIM_RS, "pub fn scim_router()"));
    out
}

/// The methods named in a method router's text (`get(..)`, `.put(..)` and so on).
fn methods_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for name in ["get", "post", "put", "patch", "delete"] {
        for (k, _) in text.match_indices(&format!("{name}(")) {
            let before = text[..k].chars().last();
            if before.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == '_')) {
                out.push(name.to_uppercase());
            }
        }
    }
    out
}

/// The (method, path) pairs of each `.route(...)` call after `start`. Routes that take a
/// module's method router are read from that module.
fn routes_in(src: &str, start: &str) -> Vec<(String, String)> {
    // Each entry: the router call as routes.rs writes it, the module's source, and the
    // function that builds the router.
    let modules = [
        ("crate::menu::method_router()", MENU_RS, "pub fn method_router()"),
        ("crate::reading_font::method_router()", READING_FONT_RS, "pub fn method_router()"),
        ("crate::units::method_router()", UNITS_RS, "pub fn method_router()"),
        ("crate::units::me_router()", UNITS_RS, "pub fn me_router()"),
    ];
    let src = src.replace("\r\n", "\n");
    let mut rest = &src[src.find(start).expect("the router function")..];
    let mut out = Vec::new();
    while let Some(i) = rest.find(".route(") {
        rest = &rest[i + ".route(".len()..];
        // The call's text, up to its closing parenthesis.
        let mut depth = 1;
        let mut end = rest.len();
        for (j, ch) in rest.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &rest[..end];
        let path = call.split('"').nth(1).expect("a route path").to_string();
        let after = &call[call.find(',').expect("a method router")..];
        let methods = match modules.iter().find(|(name, _, _)| after.contains(name)) {
            Some((_, module, func)) => {
                let module = module.replace("\r\n", "\n");
                let body = &module[module.find(func).expect(func)..];
                methods_in(&body[..body.find("\n}\n").expect("the end of the router function")])
            }
            None => methods_in(after),
        };
        assert!(!methods.is_empty(), "{path}: no methods found for this route");
        out.extend(methods.into_iter().map(|m| (m, path.clone())));
    }
    out
}

/// The quoted fields of each table row that starts with `("` between `start` and the closing
/// `];`. Field 1 is the method, field 3 the route pattern, and field 4 the rest of the row.
fn table_rows(src: &str, start: &str) -> Vec<Vec<String>> {
    let src = src.replace("\r\n", "\n");
    let from = &src[src.find(start).expect("the table")..];
    let table = &from[..from.find("\n];").expect("the end of the table")];
    table
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("(\""))
        .map(|line| line.split('"').map(String::from).collect())
        .collect()
}

/// The POLICY rows of roles.rs: (method, route pattern, least role name).
pub fn policy_rows() -> Vec<(String, String, String)> {
    table_rows(ROLES_RS, "pub const POLICY")
        .into_iter()
        .map(|parts| {
            let need = parts[4].trim_matches(|c: char| !c.is_alphabetic()).to_string();
            (parts[1].clone(), parts[3].clone(), need)
        })
        .collect()
}

/// The ALLOWED rows of outside.rs: (method, route pattern).
pub fn allowed_rows() -> Vec<(String, String)> {
    table_rows(OUTSIDE_RS, "pub const ALLOWED")
        .into_iter()
        .map(|parts| (parts[1].clone(), parts[3].clone()))
        .collect()
}

/// Whether auth.rs lets a route pattern through with no token: an exact path or a prefix in
/// `fn is_public`.
pub fn no_sign_in(pattern: &str) -> bool {
    let src = AUTH_RS.replace("\r\n", "\n");
    let body = &src[src.find("fn is_public").expect("is_public")..];
    let body = &body[..body.find("pub async fn auth_middleware").expect("auth_middleware")];
    let exact = body
        .split("path == \"")
        .skip(1)
        .filter_map(|s| s.split('"').next());
    let prefixes = body
        .split("path.starts_with(\"")
        .skip(1)
        .filter_map(|s| s.split('"').next());
    exact.clone().any(|e| e == pattern) || prefixes.clone().any(|p| pattern.starts_with(p))
}

/// The role level for a role name, as roles.rs orders them. `Public` is 0.
pub fn level(role: &str) -> u8 {
    match role {
        "Public" => 0,
        "viewer" | "Viewer" => 1,
        "operator" | "Operator" => 2,
        "editor" | "Editor" => 3,
        "admin" | "Admin" => 4,
        other => panic!("unknown role {other}"),
    }
}

/// The route pattern with each `{name}` replaced by `value(name)`.
pub fn fill_with(pattern: &str, mut value: impl FnMut(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let close = rest[i..].find('}').expect("a closed path parameter") + i;
        out.push_str(&value(&rest[i + 1..close]));
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

pub fn random_id() -> String {
    Uuid::new_v4().to_string()
}
