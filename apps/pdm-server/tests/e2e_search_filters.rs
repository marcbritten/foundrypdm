//! End-to-end check of the search filters: property value (and has-property), created /
//! modified date ranges, modified by, and the where-used filters (`used_in` / `uses`),
//! alone and combined with the existing full-text and listing filters.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!   PDM_E2E_OTHER_ORG_TOKEN   (optional) a token of a second organization, for the
//!                               cross-organization 404 check
//!
//! Every name carries a unique suffix, so the test can run twice on one server. It creates
//! projects, items, users, properties and versions: run it against a disposable server.
//!
//! Checks:
//!   1. An empty `q` runs the filters alone (all four items of the project).
//!   2. `property_key` + `property_value` match a number property by its digits and a text
//!      property exactly; `property_key` alone is "has property".
//!   3. `created_from`/`created_to` bound the creation, inclusively, and a future bound is empty.
//!   4. `modified_from` keeps the checked-in items and leaves the item with no version out.
//!   5. `modified_by` keeps only the head-version author's items.
//!   6. `used_in` gives the parts an assembly references; `uses` gives the assemblies.
//!   7. The new filters combine with `q`, `kind`, `project`, and paging fields.
//!   8. A non-date bound is `422`; a named item that is not the caller's is `404`
//!      (also across organizations, when a second token is provided).

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

async fn create_editor(client: &Client, email: &str) -> (String, String) {
    let r = client
        .post(format!("{}/users", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "email": email, "display_name": "Search Filters", "role": "editor" }))
        .send()
        .await
        .expect("POST /users");
    assert!(r.status().is_success(), "create user {email}: {}", r.status());
    let user = r.json::<Value>().await.expect("user JSON")["user"].clone();
    let user_id = user["id"].as_str().expect("user id").to_string();
    let r = client
        .post(format!("{}/users/{user_id}/tokens", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": "e2e" }))
        .send()
        .await
        .expect("POST tokens");
    assert!(r.status().is_success(), "create token: {}", r.status());
    let token = r
        .json::<Value>()
        .await
        .expect("token JSON")["token"]
        .as_str()
        .expect("token")
        .to_string();
    (token, user_id)
}

async fn new_item(client: &Client, token: &str, project_id: &str, label: &str) -> String {
    let r = client
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(token)
        .json(&json!({ "description": label, "classification": "BE" }))
        .send()
        .await
        .expect("create item");
    assert!(r.status().is_success(), "create item {label}: {}", r.status());
    r.json::<Value>()
        .await
        .expect("item JSON")["item"]["id"]
        .as_str()
        .expect("item id")
        .to_string()
}

async fn upload(client: &Client, token: &str, bytes: &'static [u8]) -> String {
    let r = client
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    let sha = r
        .json::<Value>()
        .await
        .expect("blob JSON")["blob"]["sha256"]
        .as_str()
        .expect("sha")
        .to_string();
    assert_eq!(sha, sha256_hex(bytes));
    sha
}

async fn checkout(client: &Client, token: &str, item_id: &str) {
    let r = client
        .post(format!("{}/items/{item_id}/checkout", base()))
        .bearer_auth(token)
        .json(&json!({ "workstation": "e2e-search" }))
        .send()
        .await
        .expect("checkout");
    assert_eq!(r.status(), StatusCode::OK, "checkout {item_id}");
}

/// Checks in `sha` (with optional `references`) and returns the new version id.
async fn checkin(
    client: &Client,
    token: &str,
    item_id: &str,
    sha: &str,
    filename: &str,
    references: Value,
) -> String {
    let mut body = json!({
        "sha256": sha,
        "base_version": null,
        "filename": filename,
        "workstation": "e2e-search"
    });
    if !references.is_null() {
        body["references"] = references;
    }
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("checkin");
    assert!(
        r.status().is_success(),
        "check in {item_id}: {} {}",
        r.status(),
        r.text().await.unwrap_or_default()
    );
    r.json::<Value>().await.expect("checkin JSON")["version"]["id"]
        .as_str()
        .expect("version id")
        .to_string()
}

async fn set_property(
    client: &Client,
    token: &str,
    item_id: &str,
    key: &str,
    value: Value,
    value_type: &str,
) {
    let r = client
        .put(format!("{}/items/{item_id}/properties/{key}", base()))
        .bearer_auth(token)
        .json(&json!({ "value": value, "value_type": value_type }))
        .send()
        .await
        .expect("set property");
    assert!(
        r.status().is_success(),
        "set property {key} on {item_id}: {} {}",
        r.status(),
        r.text().await.unwrap_or_default()
    );
}

/// `GET /search?{path}` as `token`; returns the status and the result item ids in order.
async fn search_ids(client: &Client, token: &str, path: &str) -> (StatusCode, Vec<String>, Value) {
    let r = client
        .get(format!("{}/search?{}", base(), path))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET /search");
    let status = r.status();
    let body: Value = r.json().await.unwrap_or(Value::Null);
    let ids = body["results"]
        .as_array()
        .map(|xs| xs.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect())
        .unwrap_or_default();
    (status, ids, body)
}

#[tokio::test]
#[ignore]
async fn e2e_search_filters_property_dates_where_used() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(60)).build().expect("client");
    let u = uuid::Uuid::new_v4().simple().to_string();
    let (token, user_id) = create_editor(&client, &format!("search-{u}@test.dev")).await;

    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin_token())
        .json(&json!({ "name": format!("SearchFilters-{u}") }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "create project: {}", r.status());
    let project_id = r
        .json::<Value>()
        .await
        .expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    // Four items: two parts with properties (and checked-in versions), an assembly that
    // references part A, and a bare item with neither property nor version.
    let part_a = new_item(&client, &token, &project_id, "Search filter bracket").await;
    let part_b = new_item(&client, &token, &project_id, "Search filter gusset").await;
    let assembly = new_item(&client, &token, &project_id, "Search filter frame").await;
    let bare = new_item(&client, &token, &project_id, "Search filter blank").await;

    checkout(&client, &token, &part_a).await;
    let ver_a = checkin(
        &client,
        &token,
        &part_a,
        &upload(&client, &token, b"search filter a").await,
        &format!("search-{u}-a.step"),
        Value::Null,
    )
    .await;
    checkout(&client, &token, &part_b).await;
    let _ver_b = checkin(
        &client,
        &token,
        &part_b,
        &upload(&client, &token, b"search filter b").await,
        &format!("search-{u}-b.dxf"),
        Value::Null,
    )
    .await;
    checkout(&client, &token, &assembly).await;
    let _ver_asm = checkin(
        &client,
        &token,
        &assembly,
        &upload(&client, &token, b"search filter asm").await,
        &format!("search-{u}-asm.iam"),
        json!([{ "version_id": ver_a, "occurrences": 2, "kind": "model" }]),
    )
    .await;

    // Properties: material as a number on both parts, a text finish on A, nothing on the rest.
    set_property(&client, &token, &part_a, "material", json!(6061), "number").await;
    set_property(&client, &token, &part_a, "finish", json!("anodised"), "text").await;
    set_property(&client, &token, &part_b, "material", json!(7075), "number").await;
    // Digits stored as text (as CAD-sourced properties often are): "6061" must match too.
    set_property(&client, &token, &part_b, "stock", json!("6061"), "text").await;

    let project = &format!("project={project_id}");

    // 1. An empty q runs the filters alone: the project's four items, in part-number order.
    let (s, ids, body) = search_ids(&client, &token, project).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids.len(), 4, "{body}");
    assert_eq!(body["total"], 4, "{body}");
    assert!(body["results"][0]["id"].is_string(), "{body}");

    // 2. Property value: digits of a number property, an exact text property, has-property.
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=material&property_value=6061")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_a.clone()], "6061: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=material&property_value=7075")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_b.clone()], "7075: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=finish&property_value=anodised")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_a.clone()], "finish: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=stock&property_value=6061")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_b.clone()], "6061 stored as text: {body}");
    // The wrong value matches nothing, even though the key exists.
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=material&property_value=5050")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "5050: {body}");
    // Has property: both material-carrying parts.
    let (s, mut ids, body) = search_ids(&client, &token, &format!("{project}&property_key=material")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    ids.sort();
    let mut want = vec![part_a.clone(), part_b.clone()];
    want.sort();
    assert_eq!(ids, want, "has material: {body}");
    // An unknown key matches nothing.
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&property_key=no_such_key")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "no_such_key: {body}");

    // 3. Created ranges, inclusive: everything inside a wide window, nothing after "now".
    let (s, ids, body) = search_ids(
        &client,
        &token,
        &format!("{project}&created_from=1970-01-01&created_to=9999-12-31"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids.len(), 4, "wide window: {body}");
    // A plain-date upper bound keeps the whole of that day: everything made today (UTC).
    let (_, _, all) = search_ids(&client, &token, project).await;
    let today = all["results"][0]["created_at"].as_str().expect("created_at")[..10].to_string();
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&created_from={today}&created_to={today}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids.len(), 4, "created today: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&created_from=9999-12-31")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "future created_from: {body}");

    // 4. Modified ranges: the three checked-in items are inside the last hour; the bare item,
    //    which has no version and so no modified time, is outside every range.
    let (s, mut ids, body) = search_ids(
        &client,
        &token,
        &format!("{project}&modified_from=1970-01-01"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    ids.sort();
    let mut checked_in = vec![part_a.clone(), part_b.clone(), assembly.clone()];
    checked_in.sort();
    assert_eq!(ids, checked_in, "modified_from: {body}");
    assert!(!ids.contains(&bare), "the bare item has no modified time: {body}");

    // 5. Modified by: only this user's checked-in items.
    let (s, mut ids, body) =
        search_ids(&client, &token, &format!("{project}&modified_by={user_id}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    ids.sort();
    assert_eq!(ids, checked_in, "modified_by: {body}");

    // 6. Where-used: the assembly's parts, and the assembly that uses part A.
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&used_in={assembly}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_a.clone()], "used_in: {body}");
    let (s, ids, body) = search_ids(&client, &token, &format!("{project}&uses={part_a}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![assembly.clone()], "uses: {body}");
    // Part B is referenced by no version; the bare item by none either.
    let (s, ids, body) = search_ids(&client, &token, &format!("{project}&uses={part_b}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "uses of B: {body}");

    // 7. Combined with the existing filters: q + property, kind + where-used, another project.
    let (s, ids, body) = search_ids(
        &client,
        &token,
        &format!("{project}&q=bracket&property_key=material&property_value=6061"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_a.clone()], "q + property: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&used_in={assembly}&kind=cad")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids, vec![part_a.clone()], "where-used + kind: {body}");
    let (s, ids, body) =
        search_ids(&client, &token, &format!("{project}&uses={part_a}&kind=dxf")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "kind dxf excludes the .iam assembly: {body}");
    // A project filter of a project with no matching item.
    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin_token())
        .json(&json!({ "name": format!("SearchFiltersEmpty-{u}") }))
        .send()
        .await
        .expect("POST /projects 2");
    assert!(r.status().is_success(), "create empty project: {}", r.status());
    let other_project = r
        .json::<Value>()
        .await
        .expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();
    let (s, ids, body) =
        search_ids(&client, &token, &format!("project={other_project}&property_key=material")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "empty project: {body}");
    // Paging fields stay alongside the new filters.
    let (s, ids, body) = search_ids(
        &client,
        &token,
        &format!("{project}&property_key=material&page=1&limit=1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids.len(), 1, "{body}");
    assert_eq!(body["total"], 2, "{body}");
    assert_eq!(body["has_more"], true, "{body}");

    // 8. Refusals: a non-date bound is 422; a named item that is not this organization's is 404.
    let (s, _, body) =
        search_ids(&client, &token, &format!("{project}&created_from=not-a-date")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation", "{body}");
    let (s, _, body) = search_ids(
        &client,
        &token,
        &format!("{project}&modified_to=12-31-9999"),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (s, _, body) =
        search_ids(&client, &token, &format!("{project}&used_in={}", uuid::Uuid::new_v4())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "unknown used_in: {body}");
    let (s, _, body) =
        search_ids(&client, &token, &format!("{project}&uses={}", uuid::Uuid::new_v4())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "unknown uses: {body}");
    // An existing item that nothing references is 200 with an empty list, not an error.
    let (s, ids, body) = search_ids(&client, &token, &format!("{project}&uses={bare}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(ids.is_empty(), "uses of the bare item: {body}");

    // Cross-organization: another organization's token cannot name our items in used_in / uses.
    if let Ok(other) = std::env::var("PDM_E2E_OTHER_ORG_TOKEN") {
        let (s, _, body) = search_ids(&client, &other, &format!("uses={part_a}")).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "other org names our item: {body}");
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is skipped");
    }

    // Clean up: the used part is refused, so the project (with all its items) goes.
    let r = client
        .delete(format!("{}/projects/{project_id}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE project");
    assert!(r.status().is_success(), "delete project: {}", r.status());
    let r = client
        .delete(format!("{}/projects/{other_project}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE empty project");
    assert!(r.status().is_success(), "delete empty project: {}", r.status());
}
