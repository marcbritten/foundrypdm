//! End-to-end check of laser-nest creation: parts whose materials or thicknesses
//! don't all match (preflight reports the mix, creation is rejected without
//! confirmation, accepted with `mixed_ok`), and per-line layer roles — the
//! flat pattern's layers listed with their guessed role, pinned to
//! cut / blind / mark / ignore on the part line, malformed plans refused.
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
            "filename": format!("part-{item}.dxf"),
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

/// An item whose head version is a multi-layer DXF, with a sheet-metal spec.
async fn sheet_part_with_layers(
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
    check_in_dxf_with_layers(c, token, &item).await;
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

/// Check in a DXF with closed geometry on three layers: an outline square
/// on `OUTLINE`, a circle on `POCKET` (a name that says nothing about depth)
/// and a line on `BEND_UP`, so the layer roles have something to act on.
async fn check_in_dxf_with_layers(c: &Client, token: &str, item: &str) {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let dxf = concat!(
        "0\nSECTION\n2\nENTITIES\n",
        "0\nLINE\n8\nOUTLINE\n10\n0\n20\n0\n11\n100\n21\n0\n",
        "0\nLINE\n8\nOUTLINE\n10\n100\n20\n0\n11\n100\n21\n60\n",
        "0\nLINE\n8\nOUTLINE\n10\n100\n20\n60\n11\n0\n21\n60\n",
        "0\nLINE\n8\nOUTLINE\n10\n0\n20\n60\n11\n0\n21\n0\n",
        "0\nCIRCLE\n8\nPOCKET\n10\n50\n20\n30\n30\n0\n40\n10\n",
        "0\nLINE\n8\nBEND_UP\n10\n5\n20\n30\n11\n95\n21\n30\n",
        "0\nENDSEC\n0\nEOF\n",
    );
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
            "filename": "panel.dxf",
        })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
}

#[tokio::test]
#[ignore]
async fn e2e_laser_nest_layer_roles_are_listed_pinned_and_validated() {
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
        Some(json!({ "name": format!("nest-layers-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();
    let part =
        sheet_part_with_layers(&c, &ed, &project, &key, "panel", "Mild steel A36", 2.0).await;

    // The flat pattern's layers come back with what the nest would guess.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{part}/flat-pattern/layers"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let layers = v["layers"].as_array().expect("layer list");
    let named = |n: &str| layers.iter().find(|l| l["layer"].as_str() == Some(n));
    assert_eq!(named("OUTLINE").expect("OUTLINE")["auto"], json!("cut"));
    assert_eq!(named("POCKET").expect("POCKET")["auto"], json!("cut"));
    assert_eq!(named("BEND_UP").expect("BEND_UP")["auto"], json!("mark"));

    // Pin what each layer is: the bend becomes a cut, the pocket goes blind
    // at 4 mm even though its name carries no depth.
    let roles = json!([
        { "layer": "BEND_UP", "role": "cut" },
        { "layer": "POCKET", "role": "blind", "depth_mm": 4.0 },
    ]);
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("layers-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "parts": [
                { "item_id": part, "quantity": 1, "layer_roles": roles },
            ],
        })),
    )
    .await;
    assert!(s.is_success(), "create with layer roles: {s} {v}");
    let nest_id = v["nest"]["id"].as_str().expect("nest id").to_string();

    // The run's part line keeps the plan.
    let (s, v) = send(&c, Method::GET, &format!("/laser-nests/{nest_id}"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let pinned = &v["detail"]["parts"][0];
    assert_eq!(pinned["layer_roles"], roles, "the plan is stored on the line");

    // An all-auto line stores no plan.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("layers-auto-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "parts": [ { "item_id": part, "quantity": 1 } ],
        })),
    )
    .await;
    assert!(s.is_success(), "create without roles: {s} {v}");
    let nest2 = v["nest"]["id"].as_str().expect("nest id").to_string();
    let (s, v) = send(&c, Method::GET, &format!("/laser-nests/{nest2}"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["detail"]["parts"][0]["layer_roles"].is_null(),
        "no plan is stored for the auto line: {v}"
    );

    // Malformed plans are refused by the preflight, which reports the problem
    // on the part line.
    for (why, bad, expect) in [
        (
            "unknown role",
            json!([{ "layer": "POCKET", "role": "drill" }]),
            "the role must be cut, blind, mark or ignore",
        ),
        (
            "blind without depth",
            json!([{ "layer": "POCKET", "role": "blind" }]),
            "needs a positive depth in mm",
        ),
        (
            "blind with zero depth",
            json!([{ "layer": "POCKET", "role": "blind", "depth_mm": 0.0 }]),
            "needs a positive depth in mm",
        ),
        (
            "a layer twice",
            json!([
                { "layer": "POCKET", "role": "cut" },
                { "layer": "pocket", "role": "mark" },
            ]),
            "appears more than once",
        ),
    ] {
        let (s, v) = send(
            &c,
            Method::POST,
            "/laser-nests/validate",
            &ed,
            Some(json!({
                "name": format!("bad-{why}-{key}"),
                "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
                "parts": [ { "item_id": part, "quantity": 1, "layer_roles": bad } ],
            })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{why}: {v}");
        assert_eq!(v["ok"], json!(false), "{why}: preflight must fail: {v}");
        let probs = v["problems"].as_array().expect("problems");
        assert!(
            probs
                .iter()
                .any(|p| p["problem"].as_str().unwrap_or("").contains(expect)),
            "{why}: expected a problem containing {expect:?} in {v}"
        );
    }

    // …and the create itself is refused with 422 before any run is queued.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("bad-create-{key}"),
            "stock_width_mm": 1000.0, "stock_height_mm": 500.0,
            "parts": [ { "item_id": part, "quantity": 1,
                         "layer_roles": json!([{ "layer": "POCKET", "role": "blind" }]) } ],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "create must refuse: {v}");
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
