//! End-to-end check of the release BOM check (issue #220): the `release_bom_check` setting is
//! `warn` (the default) or `strict`. In `strict`, a production release is refused with 409 and
//! reason `bom_unreleased` when a `model` or `assembly` line has no release, has only a
//! preliminary release, or is a name that the PDM does not hold.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval and the BOM check on and off, and creates users, a project, items, versions and
//! releases.
//!
//! Checks:
//!   1. `GET /settings/release-bom` gives `warn` by default. A non-admin `PUT` gives 403. A `PUT`
//!      with `maybe` gives 422.
//!   2. In `warn`, an assembly with a child that has no release releases, with a `child_unreleased`
//!      warning.
//!   3. In `strict`, the same assembly at a new version gives 409 `bom_unreleased`, names the child,
//!      and makes no new revision.
//!   4. In `strict`, a child with only a preliminary release and an unresolved `model` name each give
//!      409. A child that is only a `drawing` reference does not refuse.
//!   5. In `strict`, a preliminary release of the assembly works.
//!   6. In `strict`, after the child gets a production release, the production release works.
//!   7. In `strict`, an obsolete child with no release gives 409, as a child with no release does.
//!      An obsolete child with a production release releases, with a `child_obsolete` warning. In
//!      `warn`, the assembly with the obsolete child without a release releases, and its answer
//!      lists `child_obsolete` and `child_unreleased`.
//!   8. Approval: with release approval on and `strict`, a production request with an unreleased
//!      child gives 409. With `warn`, the request is made. Then `strict` refuses its approval with
//!      409 and makes no revision. After the child is released, the approval works.
//!   9. The settings go back to their defaults (`warn`, approval off), also when a check fails.
//!   10. `GET /capabilities` lists `release_bom_check`.

mod common;

use common::{admin_token, client, enabled, item_with_version, send, upload, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("release-bom-check-{key}") })),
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

/// Sets the BOM check. Returns the whole answer.
async fn set_check(c: &Client, token: &str, mode: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::PUT,
        "/settings/release-bom",
        token,
        Some(json!({ "release_bom_check": mode })),
    )
    .await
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
        Some(json!({ "workstation": "e2e-bom-check" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    let (s, blob) = upload(c, &admin, format!("release bom check {item}").into_bytes()).await;
    assert!(s.is_success(), "upload for {item}: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("bom-check-{item}.solvecraft"),
        "workstation": "e2e-bom-check",
    });
    // A new version of an item that has versions names its head as the base.
    let (s, it) = send(c, Method::GET, &format!("/items/{item}"), &admin, None).await;
    assert!(s.is_success(), "read {item}: {s} {it}");
    if let Some(seq) = it["head_version"]["seq"].as_i64() {
        body["base_version"] = json!(seq);
    }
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

/// Asks for a release of the head of `item`. Returns the whole answer and its status.
async fn release_as(c: &Client, token: &str, item: &str, body: Value) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(body),
    )
    .await
}

/// Releases the head of `item` and expects 200. Returns the whole answer.
async fn release_ok(c: &Client, token: &str, item: &str, body: Value) -> Value {
    let (s, v) = release_as(c, token, item, body).await;
    assert_eq!(s, StatusCode::OK, "release {item}: {s} {v}");
    v
}

/// The number of revisions of `item`.
async fn revision_count(c: &Client, token: &str, item: &str) -> usize {
    let (s, v) = send(c, Method::GET, &format!("/items/{item}/revisions"), token, None).await;
    assert_eq!(s, StatusCode::OK, "revisions of {item}: {v}");
    v["revisions"].as_array().map_or(0, Vec::len)
}

/// The part number of `item`.
async fn part_number(c: &Client, token: &str, item: &str) -> String {
    let (s, v) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    assert_eq!(s, StatusCode::OK, "item {item}: {v}");
    v["item"]["part_number"].as_str().expect("part number").to_string()
}

/// Moves `item` to `state` through the lifecycle route. Expects 200.
async fn set_state(c: &Client, token: &str, item: &str, state: &str) {
    let (s, v) = send(
        c,
        Method::PATCH,
        &format!("/items/{item}/lifecycle"),
        token,
        Some(json!({ "state": state })),
    )
    .await;
    assert!(s.is_success(), "move {item} to {state}: {s} {v}");
}

/// The message of a refused release, checked for its reason.
fn refusal_message(s: StatusCode, v: &Value, reason: &str) -> String {
    assert_eq!(s, StatusCode::CONFLICT, "expected a refusal: {v}");
    assert_eq!(v["error"]["reason"], reason, "{v}");
    v["error"]["message"].as_str().expect("message").to_string()
}

/// The checks. The caller puts the settings back after this returns or panics.
async fn bom_check_checks(c: Client, proj: String, editor: String, viewer: String) {
    let admin = admin_token();

    // 1. The default and the rights.
    let (s, v) = send(&c, Method::GET, "/settings/release-bom", &viewer, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["release_bom_check"], "warn", "{v}");
    let (s, v) = set_check(&c, &editor, "strict").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-admin changed the setting: {v}");
    let (s, v) = set_check(&c, &admin, "maybe").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // The children. C has no release, R is released, P has only a preliminary release and D is a
    // drawing with no release.
    let (child_c, ver_c) = item_with_version(&c, &admin, &proj, "BOM check child C").await;
    let (child_r, ver_r) = item_with_version(&c, &admin, &proj, "BOM check child R").await;
    release_ok(&c, &admin, &child_r, json!({})).await;
    let (child_p, ver_p) = item_with_version(&c, &admin, &proj, "BOM check child P").await;
    release_ok(&c, &admin, &child_p, json!({ "kind": "preliminary" })).await;
    let (_, ver_d) = item_with_version(&c, &admin, &proj, "BOM check drawing D").await;
    let pn_c = part_number(&c, &admin, &child_c).await;
    let pn_p = part_number(&c, &admin, &child_p).await;

    // 2. In warn, a child with no release still releases, with one warning.
    let asm = new_item(&c, &admin, &proj, "BOM check assembly A").await;
    checkin_with(
        &c,
        &asm,
        json!([
            { "version_id": ver_c, "occurrences": 1, "kind": "model" },
            { "version_id": ver_r, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let answer = release_ok(&c, &admin, &asm, json!({})).await;
    let warnings = answer["bom"]["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1, "{answer}");
    assert_eq!(warnings[0]["code"], "child_unreleased", "{answer}");
    assert_eq!(warnings[0]["child_item_id"], child_c.as_str(), "{answer}");

    // 3. In strict, the same assembly at a new version is refused. No revision is made.
    let (s, v) = set_check(&c, &admin, "strict").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["release_bom_check"], "strict", "{v}");
    checkin_with(
        &c,
        &asm,
        json!([
            { "version_id": ver_c, "occurrences": 1, "kind": "model" },
            { "version_id": ver_r, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let before = revision_count(&c, &admin, &asm).await;
    let (s, v) = release_as(&c, &admin, &asm, json!({})).await;
    let message = refusal_message(s, &v, "bom_unreleased");
    assert!(
        message.contains(&format!("{pn_c} v1 (no release)")),
        "the message names the child: {message}"
    );
    assert_eq!(revision_count(&c, &admin, &asm).await, before, "no revision is made");

    // 4. In strict, a preliminary-only child and an unresolved model name refuse. A drawing does not.
    let asm_p = new_item(&c, &admin, &proj, "BOM check assembly P").await;
    checkin_with(
        &c,
        &asm_p,
        json!([{ "version_id": ver_p, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let (s, v) = release_as(&c, &admin, &asm_p, json!({})).await;
    let message = refusal_message(s, &v, "bom_unreleased");
    assert!(
        message.contains(&format!("{pn_p} v1 (preliminary)")),
        "the message names the preliminary child: {message}"
    );

    let asm_n = new_item(&c, &admin, &proj, "BOM check assembly N").await;
    checkin_with(
        &c,
        &asm_n,
        json!([]),
        json!([{ "name": "far-check.sc", "occurrences": 1, "kind": "model" }]),
    )
    .await;
    let (s, v) = release_as(&c, &admin, &asm_n, json!({})).await;
    let message = refusal_message(s, &v, "bom_unreleased");
    assert!(
        message.contains("far-check.sc (not in the PDM)"),
        "the message names the unresolved name: {message}"
    );

    let asm_d = new_item(&c, &admin, &proj, "BOM check assembly D").await;
    checkin_with(
        &c,
        &asm_d,
        json!([{ "version_id": ver_d, "occurrences": 1, "kind": "drawing" }]),
        Value::Null,
    )
    .await;
    release_ok(&c, &admin, &asm_d, json!({})).await;

    // 5. In strict, a preliminary release of the refused assembly works.
    release_ok(&c, &admin, &asm_p, json!({ "kind": "preliminary" })).await;

    // 6. After the child gets a production release, the production release of the assembly works.
    release_ok(&c, &admin, &child_c, json!({})).await;
    release_ok(&c, &admin, &asm, json!({})).await;

    // 7. An obsolete child follows its release, as any child does. O has no release, then is obsolete.
    let (child_o, ver_o) = item_with_version(&c, &admin, &proj, "BOM check child O").await;
    for state in ["in_review", "released", "obsolete"] {
        set_state(&c, &admin, &child_o, state).await;
    }
    let pn_o = part_number(&c, &admin, &child_o).await;
    let asm_o = new_item(&c, &admin, &proj, "BOM check assembly O").await;
    checkin_with(
        &c,
        &asm_o,
        json!([{ "version_id": ver_o, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let before = revision_count(&c, &admin, &asm_o).await;
    let (s, v) = release_as(&c, &admin, &asm_o, json!({})).await;
    let message = refusal_message(s, &v, "bom_unreleased");
    assert!(
        message.contains(&format!("{pn_o} v1 (no release)")),
        "the message names the obsolete child: {message}"
    );
    assert_eq!(revision_count(&c, &admin, &asm_o).await, before, "no revision is made");

    // An obsolete child with a production release does not refuse. It gives only child_obsolete.
    let (child_q, ver_q) = item_with_version(&c, &admin, &proj, "BOM check child Q").await;
    release_ok(&c, &admin, &child_q, json!({})).await;
    set_state(&c, &admin, &child_q, "obsolete").await;
    let asm_q = new_item(&c, &admin, &proj, "BOM check assembly Q").await;
    checkin_with(
        &c,
        &asm_q,
        json!([{ "version_id": ver_q, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let answer = release_ok(&c, &admin, &asm_q, json!({})).await;
    let warnings = answer["bom"]["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1, "{answer}");
    assert_eq!(warnings[0]["code"], "child_obsolete", "{answer}");
    assert_eq!(warnings[0]["child_item_id"], child_q.as_str(), "{answer}");

    // In warn, the assembly with the obsolete child O releases, and lists both codes for O.
    let (s, v) = set_check(&c, &admin, "warn").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let answer = release_ok(&c, &admin, &asm_o, json!({})).await;
    let warnings = answer["bom"]["warnings"].as_array().expect("warnings array");
    for code in ["child_obsolete", "child_unreleased"] {
        assert!(
            warnings
                .iter()
                .any(|w| w["code"] == code && w["child_item_id"] == child_o.as_str()),
            "{code} for {child_o}: {answer}"
        );
    }
    let (s, v) = set_check(&c, &admin, "strict").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["release_bom_check"], "strict", "{v}");

    // 8. Approval. With approval on and strict, a new production request with an unreleased child
    // is refused at once.
    let (child_x, ver_x) = item_with_version(&c, &admin, &proj, "BOM check child X").await;
    let asm_x = new_item(&c, &admin, &proj, "BOM check assembly X").await;
    checkin_with(
        &c,
        &asm_x,
        json!([{ "version_id": ver_x, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    gate(&c, true).await;
    // Under warn, the request is made even though the child has no release.
    let (s, v) = set_check(&c, &admin, "warn").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = release_as(&c, &editor, &asm_x, json!({})).await;
    assert!(s.is_success(), "a warn request: {s} {v}");
    assert_eq!(v["status"], json!("pending_approval"), "{v}");
    let request = v["approval_request"]["id"]
        .as_str()
        .expect("approval request id")
        .to_string();

    // Under strict, a new request for another assembly with the same unreleased child is refused.
    let (s, v) = set_check(&c, &admin, "strict").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let asm_y = new_item(&c, &admin, &proj, "BOM check assembly Y").await;
    checkin_with(
        &c,
        &asm_y,
        json!([{ "version_id": ver_x, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let (s, v) = release_as(&c, &editor, &asm_y, json!({})).await;
    refusal_message(s, &v, "bom_unreleased");

    // The approval of the first request is refused, makes no revision and leaves the request open.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    refusal_message(s, &v, "bom_unreleased");
    assert_eq!(revision_count(&c, &admin, &asm_x).await, 0, "no revision is made");

    // Release the child, then approve the same request again.
    gate(&c, false).await;
    release_ok(&c, &admin, &child_x, json!({})).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    assert!(s.is_success(), "approve after the release: {s} {v}");
    assert!(v["revision"].is_object(), "{v}");

    // 10. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x == "release_bom_check")),
        "{v}"
    );

    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{proj}"), &admin, None).await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_release_bom_check_refuses_unreleased_parts_only_when_strict() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let proj = project(&c, &admin, &key).await;
    let (_, editor) = user_with_role(&c, &key, "editor").await;
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;
    gate(&c, false).await;

    let outcome = tokio::spawn(bom_check_checks(
        c.clone(),
        proj.clone(),
        editor.clone(),
        viewer.clone(),
    ))
    .await;
    // The setting goes back to its default, and approval goes off, even when a check above failed.
    set_check(&c, &admin, "warn").await;
    gate(&c, false).await;
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}
