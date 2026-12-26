//! End-to-end check of reported references: whether a check-in records that its client reported
//! its references, also as empty lists, and how the version reads show it.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Every name carries a unique suffix, so the test can run twice on one server. It creates
//! projects, items, users and versions: run it against a disposable server.
//!
//! Checks:
//!   1. A check-in with `"references": []` gives `references_reported: true` on the version.
//!   2. A check-in with no `references` and no `unresolved_references` gives `false`.
//!   3. A check-in with one reference gives `true`. A check-in with only `"unresolved_references": []`
//!      gives `true`.
//!   4. `GET /items/{id}/versions` shows the same values for each version.
//!   5. `GET /capabilities` lists `references_reported`.

mod common;

use common::{admin_token, client, enabled, random_id, send, upload, user_with_role};
use reqwest::{Client, Method};
use serde_json::{json, Value};

/// A new item in `project` with one check-in whose body is `fields` added to the usual fields.
/// Returns (item id, version id).
async fn check_in_item(c: &Client, token: &str, project: &str, key: &str, fields: Value) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": format!("Reported {key}") })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e-refs" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let (s, blob) = upload(c, token, format!("reported {key} {item}").into_bytes()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("reported-{item}.solvecraft"),
        "workstation": "e2e-refs",
    });
    if let Value::Object(extra) = fields {
        for (name, value) in extra {
            body[name] = value;
        }
    }
    let (s, v) = send(c, Method::POST, &format!("/items/{item}/checkin"), token, Some(body)).await;
    assert!(s.is_success(), "check in {key}: {s} {v}");
    let version = v["version"]["id"].as_str().expect("version id").to_string();
    (item, version)
}

#[tokio::test]
#[ignore]
async fn e2e_references_reported_record_and_read() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = random_id();
    let (_, token) = user_with_role(&c, &key, "editor").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &admin_token(),
        Some(json!({ "name": format!("Reported-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();

    // A part, used by the checks below.
    let (part, part_version) = check_in_item(&c, &token, &project, &format!("part-{key}"), json!({})).await;

    // 1. An empty references list counts as reported.
    let (empty, empty_version) = check_in_item(
        &c,
        &token,
        &project,
        &format!("empty-{key}"),
        json!({ "references": [] }),
    )
    .await;
    let (s, v) = send(&c, Method::GET, &format!("/versions/{empty_version}"), &token, None).await;
    assert!(s.is_success(), "read the version: {s} {v}");
    assert_eq!(v["version"]["references_reported"], true, "{v}");

    // 2. No list at all is not reported.
    let (plain, plain_version) = check_in_item(&c, &token, &project, &format!("plain-{key}"), json!({})).await;
    let (s, v) = send(&c, Method::GET, &format!("/versions/{plain_version}"), &token, None).await;
    assert!(s.is_success(), "read the version: {s} {v}");
    assert_eq!(v["version"]["references_reported"], false, "{v}");

    // 3a. One reference is reported.
    let (one, one_version) = check_in_item(
        &c,
        &token,
        &project,
        &format!("one-{key}"),
        json!({ "references": [{ "version_id": part_version, "occurrences": 1, "kind": "model" }] }),
    )
    .await;
    let (s, v) = send(&c, Method::GET, &format!("/versions/{one_version}"), &token, None).await;
    assert!(s.is_success(), "read the version: {s} {v}");
    assert_eq!(v["version"]["references_reported"], true, "{v}");

    // 3b. An empty unresolved list alone is reported.
    let (unresolved, unresolved_version) = check_in_item(
        &c,
        &token,
        &project,
        &format!("unresolved-{key}"),
        json!({ "unresolved_references": [] }),
    )
    .await;
    let (s, v) = send(&c, Method::GET, &format!("/versions/{unresolved_version}"), &token, None).await;
    assert!(s.is_success(), "read the version: {s} {v}");
    assert_eq!(v["version"]["references_reported"], true, "{v}");

    // 4. The version list shows the same values.
    let expected = [
        (&part, &part_version, false),
        (&empty, &empty_version, true),
        (&plain, &plain_version, false),
        (&one, &one_version, true),
        (&unresolved, &unresolved_version, true),
    ];
    for (item, version, want) in expected {
        let (s, v) = send(&c, Method::GET, &format!("/items/{item}/versions"), &token, None).await;
        assert!(s.is_success(), "list the versions: {s} {v}");
        let listed = &v["versions"][0];
        assert_eq!(listed["id"], version.as_str(), "{v}");
        assert_eq!(listed["references_reported"], want, "{v}");
    }

    // 5. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &token, None).await;
    assert!(s.is_success(), "capabilities: {s} {v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "references_reported")),
        "{v}"
    );

    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{project}"), &token, None).await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}
