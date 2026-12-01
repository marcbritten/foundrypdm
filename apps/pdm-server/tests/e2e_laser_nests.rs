//! End-to-end check of laser-nest creation with parts whose materials or
//! thicknesses don't all match: preflight reports the mix, creation is
//! rejected without confirmation, and accepted with `mixed_ok` (the user was
//! asked and chose to nest the different parts in one run anyway).
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it creates a user,
//! a project, two items and a nest.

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

/// Send a request. Returns the status and the JSON body (`Null` when there is none).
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

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("nest-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-laser-nests" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// Check in a DXF so the item's head version is itself a flat pattern.
async fn check_in_dxf(c: &Client, token: &str, item: &str) {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let dxf =
        "0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n0\n10\n0\n20\n0\n11\n100\n21\n0\n0\nENDSEC\n0\nEOF\n";
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(dxf.as_bytes().to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "upload: {}", r.status());
    let blob: Value = r.json().await.expect("blob");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": "part.dxf",
        })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
}

/// An item with a DXF head version and a sheet-metal spec (material + thickness).
async fn sheet_part(
    c: &Client,
    token: &str,
    project: &str,
    key: &str,
    name: &str,
    material: &str,
    thickness: f64,
) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": format!("nest {name}") })),
    )
    .await;
    assert!(s.is_success(), "create item {name}: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item").to_string();
    check_in_dxf(c, token, &item).await;
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/sheet-metal"),
        token,
        Some(json!({ "material": material, "thickness_mm": thickness })),
    )
    .await;
    assert!(s.is_success(), "sheet-metal {name} ({key}): {s} {v}");
    item
}

#[tokio::test]
#[ignore]
async fn e2e_laser_nest_mixed_materials_are_confirmed_not_blocked() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("nest-mixed-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();

    // Two parts, same thickness, different materials.
    let steel = sheet_part(&c, &ed, &project, &key, "steel", "Mild steel A36", 2.0).await;
    let alu = sheet_part(&c, &ed, &project, &key, "alu", "Aluminum 5052-H32", 2.0).await;
    let parts = json!([
        { "item_id": steel, "quantity": 1 },
        { "item_id": alu, "quantity": 1 },
    ]);

    // Preflight reports the mix as a problem-free, confirmable difference.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests/validate",
        &ed,
        Some(json!({
            "name": format!("mixed-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0, "parts": parts,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ok"], json!(false), "{v}");
    assert_eq!(v["mixed_material"], json!(true), "{v}");
    assert_eq!(v["mixed_thickness"], json!(false), "{v}");
    assert_eq!(v["problems"], json!([]), "the mix is not a part-line problem: {v}");

    // Unconfirmed: rejected, as before.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("mixed-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0, "parts": parts,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("share the same material"),
        "{v}"
    );

    // Confirmed (mixed_ok): the run is created, recording the first part's material.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("mixed-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "mixed_ok": true, "parts": parts,
        })),
    )
    .await;
    assert!(s.is_success(), "create mixed nest: {s} {v}");
    let nest = &v["nest"];
    assert_eq!(nest["material"], json!("Mild steel A36"), "{nest}");
    assert_eq!(nest["thickness_mm"], json!(2.0), "{nest}");
    let nest_id = nest["id"].as_str().expect("nest id").to_string();

    // Both parts are pinned in the run.
    let (s, v) = send(&c, Method::GET, &format!("/laser-nests/{nest_id}"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ids: Vec<&str> = v["detail"]["parts"]
        .as_array()
        .expect("parts")
        .iter()
        .map(|p| p["item_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![steel.as_str(), alu.as_str()], "{v}");

    // And a mix that differs only in thickness confirms the same way: two
    // parts share the material but not the thickness.
    let steel_thick =
        sheet_part(&c, &ed, &project, &key, "steel-thick", "Mild steel A36", 3.0).await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("mixed-thk-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "parts": [
                { "item_id": steel, "quantity": 1 },
                { "item_id": steel_thick, "quantity": 1 },
            ],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("same thickness"), "{v}");
    let _ = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("mixed-thk-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "mixed_ok": true,
            "parts": [
                { "item_id": steel, "quantity": 1 },
                { "item_id": steel_thick, "quantity": 1 },
            ],
        })),
    )
    .await;
}
