//! End-to-end check of the BOM that each release writes (issue #220): the lines are frozen at the
//! release, the release answer carries the counts and warnings, and the two reads give the lines.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!   PDM_E2E_OTHER_ORG_TOKEN   (optional) an admin of a second organization. The check is left out
//!                             without it.
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off and creates users, a project, items, versions and releases.
//!
//! Checks:
//!   1. An assembly with two children (model 2 and model 1). One child has a production release and
//!      one has none. The release answer has 2 parts and one `child_unreleased` warning. The read
//!      gives both lines with the pinned versions, the release label of the first child and
//!      `bom.source` `release`.
//!   2. A part with no references gets a BOM that is not null, with no lines.
//!   3. A preliminary release writes a BOM. With release approval on, the approval writes the BOM of
//!      the release that it makes.
//!   4. A name that the PDM does not hold and a drawing reference are lines of their own. The drawing
//!      gives no warning.
//!   5. A child released after the parent does not change the parent's line. The version read shows
//!      the new release.
//!   6. Another organization gets 404 on the release read.
//!   7. A viewer reads the BOM (200).
//!   8. Paging: `limit=1` gives one line and `total` 2. `limit=0` and `limit=501` give 400.
//!   9. A pinned child cannot be deleted alone. Deleting the parent takes its release and BOM.
//!  10. `GET /capabilities` lists `release_bom`.

mod common;

use common::{admin_token, client, enabled, item_with_version, send, upload, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN").ok().filter(|t| !t.is_empty())
}

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("release-bom-{key}") })),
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
/// Returns the version id.
async fn checkin_with(c: &Client, item: &str, references: Value, unresolved: Value) -> String {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-bom" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    let (s, blob) = upload(c, &admin, format!("release bom {item}").into_bytes()).await;
    assert!(s.is_success(), "upload for {item}: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("bom-{item}.solvecraft"),
        "workstation": "e2e-bom",
    });
    if !references.is_null() {
        body["references"] = references;
    }
    if !unresolved.is_null() {
        body["unresolved_references"] = unresolved;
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

/// The line of a BOM page for one child version.
fn line_for<'a>(lines: &'a Value, version: &str) -> &'a Value {
    lines
        .as_array()
        .expect("lines array")
        .iter()
        .find(|l| l["child_version_id"] == version)
        .expect("a line for the version")
}

/// The approval steps. The caller turns release approval off after this returns or panics.
async fn approval_bom(c: Client, editor: String, asm: String, ver_c: String, label_c: String) {
    let admin = admin_token();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{asm}/release"),
        &editor,
        Some(json!({})),
    )
    .await;
    assert!(
        s.is_success() && v["status"] == json!("pending_approval"),
        "gated release: {s} {v}"
    );
    let request = v["approval_request"]["id"]
        .as_str()
        .expect("approval request id")
        .to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    assert!(s.is_success(), "approve: {s} {v}");
    let rev = v["revision"]["id"].as_str().expect("revision id").to_string();

    // The approval wrote the BOM of the release that it made.
    let (s, bom) = send(
        &c,
        Method::GET,
        &format!("/releases/{rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "approved release BOM: {s} {bom}");
    assert_eq!(bom["bom"]["source"], "release", "{bom}");
    assert_eq!(bom["total"], 1, "{bom}");
    let line = line_for(&bom["lines"], &ver_c);
    assert_eq!(line["release_label"], label_c.as_str(), "{bom}");
}

#[tokio::test]
#[ignore]
async fn e2e_release_bom_is_written_and_frozen_at_each_release() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;
    let (_, editor) = user_with_role(&c, &key, "editor").await;

    // The children. A is released, C is not, D is a drawing.
    let (child_a, ver_a) = item_with_version(&c, &admin, &proj, "BOM child A").await;
    let (child_c, ver_c) = item_with_version(&c, &admin, &proj, "BOM child C").await;
    let (_, ver_d) = item_with_version(&c, &admin, &proj, "BOM drawing D").await;
    let answer_a = release_item(&c, &admin, &child_a, json!({})).await;
    let label_a = answer_a["revision"]["label"]
        .as_str()
        .expect("label of A")
        .to_string();

    // 1. An assembly that uses A twice and C once, both as models.
    let asm1 = new_item(&c, &admin, &proj, "BOM assembly one").await;
    let asm1_ver = checkin_with(
        &c,
        &asm1,
        json!([
            { "version_id": ver_a, "occurrences": 2, "kind": "model" },
            { "version_id": ver_c, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let answer = release_item(&c, &admin, &asm1, json!({})).await;
    let asm1_rev = answer["revision"]["id"].as_str().expect("revision id").to_string();
    assert!(!answer["bom"].is_null(), "the release answer has a BOM: {answer}");
    assert_eq!(answer["bom"]["lines"], 2, "{answer}");
    assert_eq!(answer["bom"]["counts"]["parts"], 2, "{answer}");
    let warnings = answer["bom"]["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1, "{answer}");
    assert_eq!(warnings[0]["code"], "child_unreleased", "{answer}");
    assert_eq!(warnings[0]["child_item_id"], child_c.as_str(), "{answer}");

    let (s, bom) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{bom}");
    assert_eq!(bom["bom"]["source"], "release", "{bom}");
    assert_eq!(bom["release"]["version_id"], asm1_ver.as_str(), "{bom}");
    assert_eq!(bom["total"], 2, "{bom}");
    assert_eq!(bom["warnings"].as_array().map(Vec::len), Some(1), "{bom}");
    let line_a = line_for(&bom["lines"], &ver_a);
    assert_eq!(line_a["child_item_id"], child_a.as_str(), "{bom}");
    assert_eq!(line_a["version"], 1, "{bom}");
    assert_eq!(line_a["kind"], "model", "{bom}");
    assert_eq!(line_a["occurrences"], 2, "{bom}");
    assert_eq!(line_a["release_label"], label_a.as_str(), "{bom}");
    assert_eq!(line_a["release_kind"], "production", "{bom}");
    assert_eq!(line_a["has_children"], json!(false), "{bom}");
    let line_c = line_for(&bom["lines"], &ver_c);
    assert_eq!(line_c["occurrences"], 1, "{bom}");
    assert!(line_c["release_label"].is_null(), "{bom}");

    // 8. Paging. The page holds one line, the total is 2 and the two pages differ.
    let (s, page1) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom?offset=0&limit=1"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page1}");
    assert_eq!(page1["lines"].as_array().map(Vec::len), Some(1), "{page1}");
    assert_eq!(page1["total"], 2, "{page1}");
    let (s, page2) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom?offset=1&limit=1"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page2}");
    assert_eq!(page2["lines"].as_array().map(Vec::len), Some(1), "{page2}");
    assert_ne!(
        page1["lines"][0]["child_version_id"],
        page2["lines"][0]["child_version_id"],
        "the pages hold different lines"
    );
    for limit in ["0", "501"] {
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/releases/{asm1_rev}/bom?limit={limit}"),
            &admin,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "limit {limit}: {v}");
    }

    // 7. A viewer reads the BOM.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom"),
        &viewer,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "viewer read: {v}");

    // 6. Another organization gets 404.
    match other_org_token() {
        Some(other) => {
            let (s, v) = send(
                &c,
                Method::GET,
                &format!("/releases/{asm1_rev}/bom"),
                &other,
                None,
            )
            .await;
            assert_eq!(s, StatusCode::NOT_FOUND, "another organization: {v}");
        }
        None => eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the other organization check is left out"),
    }

    // 5. C is released after the assembly. The frozen line keeps no release. The version read
    // shows it.
    let answer_c = release_item(&c, &admin, &child_c, json!({})).await;
    let label_c = answer_c["revision"]["label"]
        .as_str()
        .expect("label of C")
        .to_string();
    let (s, frozen) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{frozen}");
    let frozen_c = line_for(&frozen["lines"], &ver_c);
    assert!(frozen_c["release_label"].is_null(), "the frozen line keeps no release: {frozen}");
    let (s, now) = send(
        &c,
        Method::GET,
        &format!("/versions/{asm1_ver}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{now}");
    assert!(now["bom"].is_null(), "the version read has no bom key: {now}");
    assert_eq!(now["version"]["version_id"], asm1_ver.as_str(), "{now}");
    let now_c = line_for(&now["lines"], &ver_c);
    assert_eq!(now_c["release_label"], label_c.as_str(), "{now}");
    assert_eq!(now_c["release_kind"], "production", "{now}");

    // 2. A part with no references gets a BOM with no lines.
    let (leaf, _) = item_with_version(&c, &admin, &proj, "BOM leaf part").await;
    let answer_leaf = release_item(&c, &admin, &leaf, json!({})).await;
    assert!(!answer_leaf["bom"].is_null(), "a part has a BOM: {answer_leaf}");
    assert_eq!(answer_leaf["bom"]["lines"], 0, "{answer_leaf}");
    let leaf_rev = answer_leaf["revision"]["id"].as_str().expect("revision id").to_string();
    let (s, leaf_bom) = send(
        &c,
        Method::GET,
        &format!("/releases/{leaf_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{leaf_bom}");
    assert_eq!(leaf_bom["bom"]["source"], "release", "{leaf_bom}");
    assert_eq!(leaf_bom["lines"].as_array().map(Vec::len), Some(0), "{leaf_bom}");

    // 4. An assembly with a drawing and a name that the PDM does not hold.
    let asm2 = new_item(&c, &admin, &proj, "BOM assembly two").await;
    checkin_with(
        &c,
        &asm2,
        json!([{ "version_id": ver_d, "occurrences": 1, "kind": "drawing" }]),
        json!([{ "name": "far.sc", "occurrences": 1, "kind": "model" }]),
    )
    .await;
    let answer2 = release_item(&c, &admin, &asm2, json!({})).await;
    assert_eq!(answer2["bom"]["counts"]["drawings"], 1, "{answer2}");
    assert_eq!(answer2["bom"]["counts"]["unresolved"], 1, "{answer2}");
    assert_eq!(answer2["bom"]["counts"]["parts"], 0, "{answer2}");
    let warnings2 = answer2["bom"]["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings2.len(), 1, "only the name warns: {answer2}");
    assert_eq!(warnings2[0]["code"], "unresolved_reference", "{answer2}");
    assert_eq!(warnings2[0]["name"], "far.sc", "{answer2}");
    let asm2_rev = answer2["revision"]["id"].as_str().expect("revision id").to_string();
    let (s, bom2) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm2_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{bom2}");
    let lines2 = bom2["lines"].as_array().expect("lines array");
    assert_eq!(lines2.len(), 2, "{bom2}");
    assert_eq!(lines2[0]["child_version_id"], ver_d.as_str(), "the drawing comes first: {bom2}");
    assert_eq!(lines2[0]["kind"], "drawing", "{bom2}");
    assert_eq!(lines2[1]["name"], "far.sc", "the name comes last: {bom2}");
    assert!(lines2[1]["child_version_id"].is_null(), "{bom2}");

    // 3. A preliminary release writes a BOM.
    let (pre_item, _) = item_with_version(&c, &admin, &proj, "BOM preliminary part").await;
    let answer_pre = release_item(&c, &admin, &pre_item, json!({ "kind": "preliminary" })).await;
    assert_eq!(answer_pre["revision"]["kind"], "preliminary", "{answer_pre}");
    assert!(!answer_pre["bom"].is_null(), "a preliminary release has a BOM: {answer_pre}");
    let pre_rev = answer_pre["revision"]["id"].as_str().expect("revision id").to_string();
    let (s, pre_bom) = send(
        &c,
        Method::GET,
        &format!("/releases/{pre_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{pre_bom}");
    assert_eq!(pre_bom["bom"]["source"], "release", "{pre_bom}");

    // 3. With approval on, the approval writes the BOM of the release it makes. The assembly
    // uses C, which has a production release now.
    let asm3 = new_item(&c, &admin, &proj, "BOM assembly three").await;
    checkin_with(
        &c,
        &asm3,
        json!([{ "version_id": ver_c, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    gate(&c, true).await;
    let outcome = tokio::spawn(approval_bom(
        c.clone(),
        editor.clone(),
        asm3.clone(),
        ver_c.clone(),
        label_c.clone(),
    ))
    .await;
    // Approval goes off even when a check above failed.
    gate(&c, false).await;
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }

    // 9. A pinned child cannot be deleted alone. The parent's delete takes its release and BOM.
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{child_a}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "a pinned child: {v}");
    assert_eq!(v["error"]["reason"], "version_in_use", "{v}");
    let (s, v) = send(&c, Method::DELETE, &format!("/items/{asm1}"), &admin, None).await;
    assert!(s.is_success(), "delete the parent: {s} {v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{asm1_rev}/bom"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the deleted parent's BOM: {v}");

    // 10. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "release_bom")),
        "{v}"
    );

    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{proj}"), &admin, None).await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}
