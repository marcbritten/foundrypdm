//! End-to-end check of the BOM compare of two releases of one item: `GET /items/{id}/revisions/compare`.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval off and creates a project, items, versions and releases.
//!
//! The assembly has two releases. Release 1 uses BOLT v1 twice, PLATE v1 once and NUT v1 once.
//! Release 2 uses BOLT v2 three times, PLATE v1 once and WASHER v1 once. BOLT v2 has a production
//! release, and BOLT v1 had none at release 1. PLATE v1 gets a production release between the two
//! assembly releases. NUT is gone.
//!
//! Checks:
//!   1. BOLT is `changed` with the changes `quantity`, `version` and `release`. PLATE is `changed`
//!      with `release` only. WASHER is `added`. NUT is `removed`. The sides hold the quantity, the
//!      versions and the release of each release.
//!   2. The counts are 2 changed, 1 added, 1 removed and 0 same.
//!   3. The order is changed, added, removed. The two changed entries sort by part number.
//!   4. A release of another item as `b` gives 400 `not_this_item`.
//!   5. An unknown release gives 404.
//!   6. `GET /capabilities` lists `release_bom_compare`.

mod common;

use common::{admin_token, client, enabled, item_with_version, send, upload};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("release-bom-compare-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

async fn gate(c: &Client, on: bool) {
    let (s, _) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set release approval to {on}");
}

/// A new item with no version yet.
async fn new_item(c: &Client, token: &str, project: &str, description: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": description, "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create item {description}: {s} {v}");
    v["item"]["id"].as_str().expect("item id").to_string()
}

/// Checks in a new version of `item` with the given lists. `Value::Null` leaves a list out.
/// A new version of an item that has versions names its head as the base. Returns the version id.
async fn checkin_with(c: &Client, item: &str, references: Value) -> String {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-bom-compare" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    // Unique bytes for each check-in, so two versions of one item never share a hash.
    let bytes = format!("release bom compare {item} {}", uuid::Uuid::new_v4());
    let (s, blob) = upload(c, &admin, bytes.into_bytes()).await;
    assert!(s.is_success(), "upload for {item}: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("bom-compare-{item}.solvecraft"),
        "workstation": "e2e-bom-compare",
    });
    let (s, it) = send(c, Method::GET, &format!("/items/{item}"), &admin, None).await;
    assert!(s.is_success(), "read {item}: {s} {it}");
    if let Some(seq) = it["head_version"]["seq"].as_i64() {
        body["base_version"] = json!(seq);
    }
    if !references.is_null() {
        body["references"] = references;
    }
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &admin,
        Some(body),
    )
    .await;
    assert!(s.is_success(), "check in {item}: {s} {v}");
    // Drop the checkout that the check-in left, as the item helpers do.
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        &admin,
        None,
    )
    .await;
    v["version"]["id"].as_str().expect("version id").to_string()
}

/// Releases the head of `item`. Returns the whole answer.
async fn release_item(c: &Client, token: &str, item: &str, body: Value) -> Value {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release {item}: {s} {v}");
    v
}

/// The entry of a comparison for one child item.
fn entry_for<'a>(entries: &'a Value, child: &str) -> &'a Value {
    entries
        .as_array()
        .expect("entries array")
        .iter()
        .find(|e| e["child_item_id"] == child)
        .expect("an entry for the child")
}

#[tokio::test]
#[ignore]
async fn e2e_release_bom_compare_shows_the_changes_between_two_releases() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;

    // The parts. Only BOLT gets a second version and a release of its own.
    let (bolt, bolt_v1) = item_with_version(&c, &admin, &proj, "BOM compare bolt").await;
    let (plate, plate_v1) = item_with_version(&c, &admin, &proj, "BOM compare plate").await;
    let (nut, nut_v1) = item_with_version(&c, &admin, &proj, "BOM compare nut").await;

    // Release 1 of the assembly: BOLT v1 twice, PLATE v1 once, NUT v1 once.
    let asm = new_item(&c, &admin, &proj, "BOM compare assembly").await;
    checkin_with(
        &c,
        &asm,
        json!([
            { "version_id": bolt_v1, "occurrences": 2, "kind": "model" },
            { "version_id": plate_v1, "occurrences": 1, "kind": "model" },
            { "version_id": nut_v1, "occurrences": 1, "kind": "model" },
        ]),
    )
    .await;
    let answer1 = release_item(&c, &admin, &asm, json!({})).await;
    let rel1 = answer1["revision"]["id"].as_str().expect("revision id of release 1").to_string();

    // Between the two assembly releases: PLATE v1 gets a production release, and BOLT v2 is
    // checked in and released.
    let answer_plate = release_item(&c, &admin, &plate, json!({})).await;
    let plate_label = answer_plate["revision"]["label"]
        .as_str()
        .expect("label of the PLATE release")
        .to_string();
    let bolt_v2 = checkin_with(&c, &bolt, Value::Null).await;
    let answer_bolt = release_item(&c, &admin, &bolt, json!({})).await;
    let bolt_label = answer_bolt["revision"]["label"]
        .as_str()
        .expect("label of the BOLT release")
        .to_string();
    let bolt_rel = answer_bolt["revision"]["id"].as_str().expect("revision id of BOLT").to_string();
    assert_ne!(bolt_v2, bolt_v1, "BOLT has a second version");

    // Release 2 of the assembly: BOLT v2 three times, PLATE v1 once, WASHER v1 once.
    let (washer, washer_v1) = item_with_version(&c, &admin, &proj, "BOM compare washer").await;
    checkin_with(
        &c,
        &asm,
        json!([
            { "version_id": bolt_v2, "occurrences": 3, "kind": "model" },
            { "version_id": plate_v1, "occurrences": 1, "kind": "model" },
            { "version_id": washer_v1, "occurrences": 1, "kind": "model" },
        ]),
    )
    .await;
    let answer2 = release_item(&c, &admin, &asm, json!({})).await;
    let rel2 = answer2["revision"]["id"].as_str().expect("revision id of release 2").to_string();

    // 1 and 2. The entries, the sides and the counts.
    let (s, cmp) = send(
        &c,
        Method::GET,
        &format!("/items/{asm}/revisions/compare?a={rel1}&b={rel2}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{cmp}");
    assert_eq!(cmp["a"]["revision_id"], rel1.as_str(), "{cmp}");
    assert_eq!(cmp["b"]["revision_id"], rel2.as_str(), "{cmp}");
    let entries = &cmp["entries"];
    assert_eq!(entries.as_array().map(Vec::len), Some(4), "{cmp}");

    let bolt_entry = entry_for(entries, &bolt);
    assert_eq!(bolt_entry["status"], "changed", "{cmp}");
    assert_eq!(bolt_entry["changes"], json!(["quantity", "version", "release"]), "{cmp}");
    assert_eq!(bolt_entry["a"]["quantity"], 2, "{cmp}");
    assert_eq!(bolt_entry["a"]["versions"], json!([1]), "{cmp}");
    assert!(bolt_entry["a"]["release_label"].is_null(), "BOLT had no release at release 1: {cmp}");
    assert_eq!(bolt_entry["b"]["quantity"], 3, "{cmp}");
    assert_eq!(bolt_entry["b"]["versions"], json!([2]), "{cmp}");
    assert_eq!(bolt_entry["b"]["release_label"], bolt_label.as_str(), "{cmp}");
    assert_eq!(bolt_entry["b"]["release_kind"], "production", "{cmp}");

    let plate_entry = entry_for(entries, &plate);
    assert_eq!(plate_entry["status"], "changed", "{cmp}");
    assert_eq!(plate_entry["changes"], json!(["release"]), "{cmp}");
    assert_eq!(plate_entry["a"]["quantity"], 1, "{cmp}");
    assert!(plate_entry["a"]["release_label"].is_null(), "{cmp}");
    assert_eq!(plate_entry["b"]["release_label"], plate_label.as_str(), "{cmp}");

    let washer_entry = entry_for(entries, &washer);
    assert_eq!(washer_entry["status"], "added", "{cmp}");
    assert!(washer_entry["a"].is_null(), "{cmp}");
    assert_eq!(washer_entry["b"]["quantity"], 1, "{cmp}");

    let nut_entry = entry_for(entries, &nut);
    assert_eq!(nut_entry["status"], "removed", "{cmp}");
    assert!(nut_entry["b"].is_null(), "{cmp}");
    assert_eq!(nut_entry["a"]["quantity"], 1, "{cmp}");

    assert_eq!(
        cmp["counts"],
        json!({ "added": 1, "removed": 1, "changed": 2, "same": 0 }),
        "{cmp}"
    );

    // 3. The order: changed, added, removed. The two changed entries sort by part number.
    let statuses: Vec<&str> = entries
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| e["status"].as_str().expect("status"))
        .collect();
    assert_eq!(statuses, ["changed", "changed", "added", "removed"], "{cmp}");
    let first = entries[0]["part_number"].as_str().expect("part number");
    let second = entries[1]["part_number"].as_str().expect("part number");
    assert!(first <= second, "changed entries sort by part number: {cmp}");

    // 4. A release of another item as b.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{asm}/revisions/compare?a={rel1}&b={bolt_rel}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["reason"], "not_this_item", "{v}");

    // 5. An unknown release.
    let unknown = uuid::Uuid::new_v4();
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{asm}/revisions/compare?a={rel1}&b={unknown}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    // 6. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "release_bom_compare")),
        "{v}"
    );

    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{proj}"), &admin, None).await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}
