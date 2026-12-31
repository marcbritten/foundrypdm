//! End-to-end check of the required properties of a production release: the
//! `release_required_properties` setting, the check at release, and the check of one version.
//! A rule is `off` (the default), `warn` or `strict`, per design kind (part, assembly, drawing). In
//! `strict`, a production release is refused with 409 and reason `properties_missing` while a key
//! has no value.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval and the required properties on and off, and creates users, a project, items, versions
//! and releases.
//!
//! Checks:
//!   1. `GET /settings/release-properties` gives `off` with no keys for each kind, and `used_keys`.
//!      A non-admin `PUT` gives 403. A `PUT` with an unknown mode, an unknown kind, no kind, an
//!      empty key or a repeated key gives 422, and stores nothing.
//!   2. A `PUT` that names one kind keeps the other kinds.
//!   3. In `strict`, a part with no value for `material` gives 409 `properties_missing`, names the
//!      key, and makes no revision. The message names only the item page, because the agent copies
//!      no design properties from a `.step` file. A check-in of the same item still works.
//!   4. A preliminary release works while the value is missing.
//!   5. After a value is set, the production release works, and its answer lists no missing key.
//!   6. In `warn`, a production release works and its answer lists the missing key.
//!   7. `GET /versions/{id}/release-properties` gives the kind, the mode, the missing keys and
//!      `from_design` (empty for a `.step` file).
//!   8. With release approval on and `strict`, a production request with no value gives 409 and
//!      makes no revision. With `off`, the request is made. Then `strict` refuses its approval with
//!      409 and the request stays open. A rejection closes it.
//!   9. In `strict`, a key with the prefix `erp.` is missing until a service token with the scope
//!      `erp.write` writes a value. Then the production release works.
//!  10. The settings go back to `off`, and approval goes off, also when a check fails.
//!  11. `GET /capabilities` lists `release_required_properties`.
//!
//! Optional: `PDM_E2E_OTHER_ORG_TOKEN` (an admin or editor of a second organization). Without it,
//! the cross-organization check of the version route is skipped.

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
        Some(json!({ "name": format!("release-properties-{key}") })),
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

/// Sets the rule of one kind. Returns the whole answer.
async fn set_rule(c: &Client, token: &str, kind: &str, mode: &str, keys: &[&str]) -> (StatusCode, Value) {
    send(
        c,
        Method::PUT,
        "/settings/release-properties",
        token,
        Some(json!({ kind: { "mode": mode, "keys": keys } })),
    )
    .await
}

/// Sets the rule of one kind and expects 200.
async fn set_rule_ok(c: &Client, kind: &str, mode: &str, keys: &[&str]) -> Value {
    let (s, v) = set_rule(c, &admin_token(), kind, mode, keys).await;
    assert_eq!(s, StatusCode::OK, "set {kind} to {mode}: {v}");
    v
}

/// Releases the head of `item` as `token`. Returns the whole answer and its status.
async fn release_as(c: &Client, token: &str, item: &str, body: Value) -> (StatusCode, Value) {
    send(c, Method::POST, &format!("/items/{item}/release"), token, Some(body)).await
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

/// Sets a text property on `item`. Expects success.
async fn set_text(c: &Client, token: &str, item: &str, key: &str, value: &str) {
    let (s, v) = send(
        c,
        Method::PUT,
        &format!("/items/{item}/properties/{key}"),
        token,
        Some(json!({ "value": value, "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "set {key} on {item}: {s} {v}");
}

/// A service account for `key` and its token: (account id, token value). The token carries the
/// current service scopes, `erp.write` among them.
async fn service_token(c: &Client, key: &str) -> (String, String) {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::POST,
        "/service-accounts",
        &admin,
        Some(json!({ "name": format!("required-properties-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create service account: {s} {v}");
    let id = v["service_account"]["id"].as_str().expect("account id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/service-accounts/{id}/tokens"),
        &admin,
        Some(json!({ "name": "erp-token" })),
    )
    .await;
    assert!(s.is_success(), "issue token: {s} {v}");
    let token = v["token"].as_str().expect("token").to_string();
    (id, token)
}

/// The message of a refused release, checked for its reason.
fn refusal_message(s: StatusCode, v: &Value, reason: &str) -> String {
    assert_eq!(s, StatusCode::CONFLICT, "expected a refusal: {v}");
    assert_eq!(v["error"]["reason"], reason, "{v}");
    v["error"]["message"].as_str().expect("message").to_string()
}

/// The checks. The caller puts the settings back after this returns or panics.
async fn required_properties_checks(c: Client, proj: String, editor: String, viewer: String) {
    let admin = admin_token();

    // 1. The default, the rights and the refusals.
    let (s, v) = send(&c, Method::GET, "/settings/release-properties", &viewer, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for kind in ["part", "assembly", "drawing"] {
        assert_eq!(v[kind], json!({ "mode": "off", "keys": [] }), "{kind}: {v}");
    }
    assert!(v["used_keys"].is_array(), "{v}");

    let (s, v) = set_rule(&c, &editor, "part", "strict", &["material"]).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-admin changed the rule: {v}");

    let refused = [
        json!({ "part": { "mode": "maybe", "keys": [] } }),
        json!({ "sheet": { "mode": "warn", "keys": [] } }),
        json!({}),
        json!({ "part": { "mode": "warn", "keys": ["  "] } }),
        json!({ "part": { "mode": "warn", "keys": ["material", " material "] } }),
    ];
    for body in refused {
        let (s, v) = send(&c, Method::PUT, "/settings/release-properties", &admin, Some(body.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {v}");
    }
    // Nothing was stored by the refusals.
    let (_, v) = send(&c, Method::GET, "/settings/release-properties", &admin, None).await;
    assert_eq!(v["part"], json!({ "mode": "off", "keys": [] }), "{v}");

    // 2. A kind that the body does not name keeps its rule.
    set_rule_ok(&c, "assembly", "warn", &["finish"]).await;
    let v = set_rule_ok(&c, "part", "strict", &["material"]).await;
    assert_eq!(v["assembly"], json!({ "mode": "warn", "keys": ["finish"] }), "{v}");
    assert_eq!(v["part"], json!({ "mode": "strict", "keys": ["material"] }), "{v}");
    assert_eq!(v["drawing"], json!({ "mode": "off", "keys": [] }), "{v}");
    let v = set_rule_ok(&c, "assembly", "off", &[]).await;
    assert_eq!(v["part"], json!({ "mode": "strict", "keys": ["material"] }), "{v}");

    // 3. In strict, a part with no value is refused. Its check-in still works.
    let (no_value, _) = item_with_version(&c, &admin, &proj, "Required property part P1").await;
    let (s, v) = release_as(&c, &editor, &no_value, json!({})).await;
    let message = refusal_message(s, &v, "properties_missing");
    assert!(message.contains("material"), "{message}");
    assert!(message.contains("was not released"), "{message}");
    assert!(!message.contains("design properties"), "the agent copies none from a .step file: {message}");
    assert_eq!(revision_count(&c, &admin, &no_value).await, 0, "no revision is made");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{no_value}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-required-properties" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let (s, blob) = upload(&c, &admin, format!("required {no_value}").into_bytes()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let (s, it) = send(&c, Method::GET, &format!("/items/{no_value}"), &admin, None).await;
    assert!(s.is_success(), "read {no_value}: {s} {it}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("required-{no_value}.step"),
        "workstation": "e2e-required-properties",
    });
    // A new version of an item that has versions names its head as the base.
    if let Some(seq) = it["head_version"]["seq"].as_i64() {
        body["base_version"] = json!(seq);
    }
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{no_value}/checkin"),
        &admin,
        Some(body),
    )
    .await;
    assert!(s.is_success(), "a check-in asks for no value: {s} {v}");
    let _ = send(&c, Method::DELETE, &format!("/items/{no_value}/checkout"), &admin, None).await;

    // 4. A preliminary release works while the value is missing.
    let (prelim, _) = item_with_version(&c, &admin, &proj, "Required property part P2").await;
    let v = release_ok(&c, &editor, &prelim, json!({ "kind": "preliminary" })).await;
    assert_eq!(v["revision"]["kind"], "preliminary", "{v}");

    // 5. With the value set, the production release works and lists no missing key.
    set_text(&c, &editor, &no_value, "material", "oak").await;
    let (_, v) = send(&c, Method::GET, "/settings/release-properties", &admin, None).await;
    assert!(
        v["used_keys"].as_array().is_some_and(|keys| keys.iter().any(|k| k == "material")),
        "{v}"
    );
    let v = release_ok(&c, &editor, &no_value, json!({})).await;
    assert_eq!(v["revision"]["kind"], "production", "{v}");
    assert_eq!(v["required_properties"]["mode"], "strict", "{v}");
    assert_eq!(v["required_properties"]["missing"], json!([]), "{v}");

    // 6. In warn, the release works and its answer lists the missing key.
    set_rule_ok(&c, "part", "warn", &["material", "finish"]).await;
    let (warned, warned_version) = item_with_version(&c, &admin, &proj, "Required property part W").await;
    set_text(&c, &editor, &warned, "material", "ash").await;
    let v = release_ok(&c, &editor, &warned, json!({})).await;
    assert_eq!(v["required_properties"]["mode"], "warn", "{v}");
    assert_eq!(v["required_properties"]["missing"], json!(["finish"]), "{v}");
    assert_eq!(v["required_properties"]["required"], json!(["material", "finish"]), "{v}");

    // 7. The version route gives the same check, with the values now.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/versions/{warned_version}/release-properties"),
        &viewer,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["version_id"], warned_version.as_str(), "{v}");
    assert_eq!(v["kind"], "part", "{v}");
    assert_eq!(v["mode"], "warn", "{v}");
    assert_eq!(v["missing"], json!(["finish"]), "{v}");
    // The agent copies no design properties from a .step file.
    assert_eq!(v["from_design"], json!([]), "{v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/versions/{}/release-properties", uuid::Uuid::new_v4()),
        &viewer,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown version: {v}");
    match std::env::var("PDM_E2E_OTHER_ORG_TOKEN") {
        Ok(other) => {
            let (s, v) = send(
                &c,
                Method::GET,
                &format!("/versions/{warned_version}/release-properties"),
                &other,
                None,
            )
            .await;
            assert_eq!(s, StatusCode::NOT_FOUND, "another organization's version: {v}");
        }
        Err(_) => eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is skipped"),
    }

    // 8. Approval: a strict request with no value is refused. An off request waits, and strict
    // refuses its approval.
    gate(&c, true).await;
    set_rule_ok(&c, "part", "strict", &["material"]).await;
    let (asked, _) = item_with_version(&c, &admin, &proj, "Required property part A").await;
    let (s, v) = release_as(&c, &editor, &asked, json!({})).await;
    refusal_message(s, &v, "properties_missing");
    assert_eq!(revision_count(&c, &admin, &asked).await, 0, "no revision is made");

    set_rule_ok(&c, "part", "off", &[]).await;
    let (s, v) = release_as(&c, &editor, &asked, json!({})).await;
    assert_eq!(s, StatusCode::OK, "an off request: {s} {v}");
    assert_eq!(v["status"], "pending_approval", "{v}");
    assert_eq!(v["required_properties"]["kind"], "part", "{v}");
    assert_eq!(v["required_properties"]["mode"], "off", "{v}");
    let request = v["approval_request"]["id"].as_str().expect("request id").to_string();

    set_rule_ok(&c, "part", "strict", &["material"]).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    let message = refusal_message(s, &v, "properties_missing");
    assert!(
        message.ends_with("Reject this request first, because it keeps the values that the approver saw."),
        "{message}"
    );
    assert_eq!(revision_count(&c, &admin, &asked).await, 0, "no revision is made");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "reject" })),
    )
    .await;
    assert!(s.is_success(), "reject the request: {s} {v}");
    gate(&c, false).await;

    // 9. An `erp.` key counts only after a service token writes it.
    set_rule_ok(&c, "part", "strict", &["erp.cost_center"]).await;
    let (erp_item, _) = item_with_version(&c, &admin, &proj, "Required property part E").await;
    let (s, v) = release_as(&c, &editor, &erp_item, json!({})).await;
    let message = refusal_message(s, &v, "properties_missing");
    assert!(message.contains("erp.cost_center"), "{message}");
    assert_eq!(revision_count(&c, &admin, &erp_item).await, 0, "no revision is made");

    let (account, token) = service_token(&c, &uuid::Uuid::new_v4().to_string()).await;
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{erp_item}/properties/erp.cost_center"),
        &token,
        Some(json!({ "value": "   ", "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "set a blank erp value: {s} {v}");
    let (s, v) = release_as(&c, &editor, &erp_item, json!({})).await;
    refusal_message(s, &v, "properties_missing");

    set_text(&c, &token, &erp_item, "erp.cost_center", "CC-42").await;
    let v = release_ok(&c, &editor, &erp_item, json!({})).await;
    assert_eq!(v["revision"]["kind"], "production", "{v}");
    assert_eq!(v["required_properties"]["mode"], "strict", "{v}");
    assert_eq!(v["required_properties"]["required"], json!(["erp.cost_center"]), "{v}");
    assert_eq!(v["required_properties"]["missing"], json!([]), "{v}");

    let (s, v) = send(&c, Method::DELETE, &format!("/service-accounts/{account}"), &admin, None).await;
    assert!(s.is_success(), "delete the service account: {s} {v}");

    // 11. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x == "release_required_properties")),
        "{v}"
    );

    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{proj}"), &admin, None).await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_release_properties_refuse_a_missing_value_only_when_strict() {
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

    let outcome = tokio::spawn(required_properties_checks(
        c.clone(),
        proj.clone(),
        editor.clone(),
        viewer.clone(),
    ))
    .await;
    // The rules go back to off, and approval goes off, even when a check above failed.
    for kind in ["part", "assembly", "drawing"] {
        set_rule(&c, &admin, kind, "off", &[]).await;
    }
    gate(&c, false).await;
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}
