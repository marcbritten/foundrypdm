//! End-to-end check of part documents (issue #83): a part owns documents stored under it and
//! links shared documents kept elsewhere by their id; the part's file list shows both; a
//! release pins the exact version of every document; replacing a shared document keeps earlier
//! releases and their pinned bytes; moving a shared document keeps its links; a document whose
//! version a release pinned cannot be deleted alone, and a part's owned documents go with it.
//! A release request pins the documents the approver saw: a document added, removed or checked
//! in after the request refuses the approve (release_documents_changed). An archived document
//! is out of the file list and out of the pins, but the part can still delete it. A document
//! cannot own or link a document; moving a part takes its owned documents with it; and a
//! checked-out document refuses the part's delete.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//! Optional:
//!   PDM_E2E_OTHER_ORG_TOKEN  (a member of a second organization, for the cross-organization check)
//!
//! Run against a disposable server, never one people use: it creates users, a project, items,
//! folders, documents and releases.

use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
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

/// Upload bytes as a blob. Returns (status, blob record).
async fn upload(c: &Client, token: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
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

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("doc-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-part-documents" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// A new project, its id.
async fn project(c: &Client, name: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        &admin_token(),
        Some(json!({ "name": name })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

/// A new folder in `project`, its id.
async fn folder(c: &Client, project: &str, name: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/folders"),
        &admin_token(),
        Some(json!({ "name": name })),
    )
    .await;
    assert!(s.is_success(), "create folder: {s}");
    v["folder"]["id"].as_str().expect("folder id").to_string()
}

/// A new item with one checked-in version: (item id, head version id). The version's bytes are
/// `format!("item {item_id}")`, as the sweep helper makes them.
async fn item_with_version(
    c: &Client,
    project: &str,
    folder: Option<&str>,
    description: &str,
) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &admin_token(),
        Some(json!({ "description": description, "folder_id": folder })),
    )
    .await;
    assert!(s.is_success(), "create item: {s}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    checkin(
        c,
        &item,
        format!("item {item}").as_bytes(),
        &format!("part-{item}.step"),
    )
    .await;
    let (_, detail) = send(
        c,
        Method::GET,
        &format!("/items/{item}"),
        &admin_token(),
        None,
    )
    .await;
    let version = detail["head_version"]["id"]
        .as_str()
        .expect("head version id")
        .to_string();
    (item, version)
}

/// Check a version in on `item` (checkout, upload, checkin, end the lock). The check-in is
/// based on the version the item shows now, as the portal does. Returns the head version's id
/// after the check-in.
async fn checkin(c: &Client, item: &str, bytes: &[u8], filename: &str) -> String {
    let (_, detail) = send(
        c,
        Method::GET,
        &format!("/items/{item}"),
        &admin_token(),
        None,
    )
    .await;
    let base = detail["head_version"]["seq"].as_i64();
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin_token(),
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s}");
    let (s, blob) = upload(c, &admin_token(), bytes.to_vec()).await;
    assert!(s.is_success(), "upload: {s}");
    let mut body = json!({ "sha256": blob["blob"]["sha256"], "filename": filename });
    if let Some(base) = base {
        body["base_version"] = json!(base);
    }
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &admin_token(),
        Some(body),
    )
    .await;
    assert!(s.is_success(), "checkin {item}: {s} {v}");
    let (_, detail) = send(
        c,
        Method::GET,
        &format!("/items/{item}"),
        &admin_token(),
        None,
    )
    .await;
    detail["head_version"]["id"]
        .as_str()
        .expect("head version id")
        .to_string()
}

/// The documents of `item` (GET /items/{id}/documents), asserted to load.
async fn documents(c: &Client, item: &str) -> Vec<Value> {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/documents"),
        &admin_token(),
        None,
    )
    .await;
    assert!(s.is_success(), "list documents: {s} {v}");
    v["documents"].as_array().cloned().unwrap_or_default()
}

/// Turn the organization's release approval gate on or off. The gate is organization-wide and
/// shared with the other e2e files: a file that turns it on turns it off again, even when a
/// step fails, so a later run on this database does not start gated.
async fn set_release_gate(c: &Client, on: bool) {
    let (s, v) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert!(s.is_success(), "set release approval to {on}: {s} {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_part_documents_owned_shared_and_releases_pin_them() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let token = admin_token();

    // The server has the feature.
    let r = c
        .get(format!("{}/capabilities", base()))
        .send()
        .await
        .expect("capabilities");
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.expect("json");
    let features = v["features"].as_array().expect("features");
    assert!(
        features.iter().any(|f| f == "part_documents"),
        "capabilities lists part_documents: {v}"
    );

    // The earlier sections release directly: the gate must be off. It is organization-wide,
    // and a crashed earlier run could have left it on.
    set_release_gate(&c, false).await;

    let stamp = uuid::Uuid::new_v4();
    let project = project(&c, &format!("Doc e2e {stamp}")).await;
    let shared_folder = folder(&c, &project, "Shared documents").await;
    let other_folder = folder(&c, &project, "Elsewhere").await;

    // Two parts, each with a design version.
    let (part_a, _av) = item_with_version(&c, &project, None, "Part A").await;
    let (part_b, _bv) = item_with_version(&c, &project, None, "Part B").await;

    // ── An owned document: uploaded to the part, stored under it ─────────────────────
    let owned_bytes = b"bearing datasheet v1".to_vec();
    let (s, blob) = upload(&c, &token, owned_bytes.clone()).await;
    assert!(s.is_success(), "upload owned v1: {s}");
    let owned_sha = blob["blob"]["sha256"].as_str().expect("sha").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_a}/documents"),
        &token,
        Some(
            json!({ "filename": "bearing-datasheet.pdf", "sha256": owned_sha,
                     "mime_type": "application/pdf" }),
        ),
    )
    .await;
    assert!(s.is_success(), "create owned document: {s} {v}");
    let owned = v["document"]["document_id"]
        .as_str()
        .expect("document id")
        .to_string();
    assert_eq!(v["document"]["owned"], true);
    assert_eq!(v["document"]["head_seq"], 1);
    let owned_pn = v["document"]["part_number"]
        .as_str()
        .expect("part number")
        .to_string();
    assert!(!owned_pn.is_empty(), "the document has its own part number");

    // It is in the part's file list, and hidden from the project's item list.
    let docs = documents(&c, &part_a).await;
    assert_eq!(docs.len(), 1, "the part lists its owned document: {docs:?}");
    assert_eq!(docs[0]["document_id"], owned);
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/projects/{project}/items?limit=100"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let listed: Vec<&str> = v["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(
        !listed.contains(&owned.as_str()),
        "an owned document is not in the item list"
    );
    // It is still reachable by id, and its own page works.
    let (s, _) = send(&c, Method::GET, &format!("/items/{owned}"), &token, None).await;
    assert!(s.is_success(), "the owned document has a page of its own");

    // A second version of the owned document: checkout, upload, checkin.
    let owned_v2_bytes = b"bearing datasheet v2".to_vec();
    let (s, blob) = upload(&c, &token, owned_v2_bytes.clone()).await;
    assert!(s.is_success());
    let owned_sha2 = blob["blob"]["sha256"].as_str().expect("sha").to_string();
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/items/{owned}/checkout"),
        &token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout the owned document: {s}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{owned}/checkin"),
        &token,
        Some(json!({ "sha256": owned_sha2, "filename": "bearing-datasheet.pdf",
                     "base_version": 1 })),
    )
    .await;
    assert!(s.is_success(), "checkin the owned document v2: {s} {v}");
    let (_, detail) = send(&c, Method::GET, &format!("/items/{owned}"), &token, None).await;
    assert_eq!(detail["head_version"]["seq"], 2);
    let owned_v1_version = detail["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .find(|v| v["seq"] == 1)
        .expect("v1")["id"]
        .as_str()
        .expect("v1 id")
        .to_string();

    // ── A shared document: one item in a managed folder, linked from both parts ──────
    let (shared, shared_v1) =
        item_with_version(&c, &project, Some(&shared_folder), "M6 insert datasheet").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_a}/document-links"),
        &token,
        Some(json!({ "document_id": shared, "role": "datasheet" })),
    )
    .await;
    assert!(s.is_success(), "link the shared document to A: {s} {v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_b}/document-links"),
        &token,
        Some(json!({ "document_id": shared })),
    )
    .await;
    assert!(s.is_success(), "link the shared document to B: {s} {v}");
    assert_eq!(
        v["role"], "document",
        "an empty role is the plain document role"
    );

    // The document's where-used lists both parts.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{shared}/where-used"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "where-used of the shared document: {s}");
    let parts = v["where_used"]["document_parts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(parts.len(), 2, "both parts use the document: {parts:?}");
    assert!(parts
        .iter()
        .any(|p| p["item_id"] == part_a && p["owned"] == false && p["role"] == "datasheet"));
    assert!(parts
        .iter()
        .any(|p| p["item_id"] == part_b && p["owned"] == false));

    // The part's file list shows the shared document with its role.
    let docs = documents(&c, &part_a).await;
    assert_eq!(docs.len(), 2, "A owns one and links one: {docs:?}");
    let shared_row = docs
        .iter()
        .find(|d| d["document_id"] == shared)
        .expect("shared row");
    assert_eq!(shared_row["owned"], false);
    assert_eq!(shared_row["role"], "datasheet");
    assert_eq!(shared_row["head_version_id"], shared_v1);

    // Linking an owned document, a document to itself, or the same link twice is refused.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_b}/document-links"),
        &token,
        Some(json!({ "document_id": owned })),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "an owned document cannot be linked: {v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_a}/document-links"),
        &token,
        Some(json!({ "document_id": part_a })),
    )
    .await;
    assert!(
        s.is_client_error(),
        "an item cannot link to itself: {s} {v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_a}/document-links"),
        &token,
        Some(json!({ "document_id": shared, "role": "datasheet" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "the link already exists: {v}");

    // ── Releasing A pins the owned document at v2 and the shared document at v1 ──────
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_a}/release"),
        &token,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "release A: {s} {v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{part_a}/revisions"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let rev_a = v["revisions"]
        .as_array()
        .expect("revisions")
        .first()
        .cloned()
        .expect("revision A");
    let pinned = rev_a["documents"]
        .as_array()
        .cloned()
        .expect("pinned documents");
    assert_eq!(
        pinned.len(),
        2,
        "A's release pins both documents: {pinned:?}"
    );
    let pin_owned = pinned
        .iter()
        .find(|d| d["document_id"] == owned)
        .expect("owned pin");
    assert_eq!(
        pin_owned["seq"], 2,
        "the owned document is pinned at its head, v2"
    );
    assert_eq!(pin_owned["shared"], false);
    let pin_shared = pinned
        .iter()
        .find(|d| d["document_id"] == shared)
        .expect("shared pin");
    assert_eq!(pin_shared["seq"], 1, "the shared document is pinned at v1");
    assert_eq!(pin_shared["shared"], true);
    assert_eq!(pin_shared["role"], "datasheet");
    let pin_shared_version = pin_shared["version_id"]
        .as_str()
        .expect("pinned version")
        .to_string();
    assert_eq!(pin_shared_version, shared_v1);

    // ── Replacing the shared document keeps A's release and its pinned bytes ─────────
    let shared_v2_bytes = b"m6 insert datasheet rev B".to_vec();
    let shared_v2 = checkin(&c, &shared, &shared_v2_bytes, "m6-datasheet.pdf").await;
    assert_ne!(shared_v2, shared_v1);

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_b}/release"),
        &token,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "release B: {s} {v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{part_b}/revisions"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let rev_b = v["revisions"]
        .as_array()
        .expect("revisions")
        .first()
        .cloned()
        .expect("revision B");
    let pinned_b = rev_b["documents"]
        .as_array()
        .cloned()
        .expect("pinned documents");
    assert_eq!(pinned_b.len(), 1);
    assert_eq!(pinned_b[0]["document_id"], shared);
    assert_eq!(pinned_b[0]["seq"], 2, "B's release pins the new version");

    // A's release still pins v1, and those bytes are still downloadable.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{part_a}/revisions"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let rev_a2 = v["revisions"]
        .as_array()
        .expect("revisions")
        .first()
        .cloned()
        .expect("revision A");
    let pin_shared2 = rev_a2["documents"]
        .as_array()
        .expect("documents")
        .iter()
        .find(|d| d["document_id"] == shared)
        .expect("shared pin")
        .clone();
    assert_eq!(
        pin_shared2["seq"], 1,
        "replacing the document did not touch A's release"
    );
    assert_eq!(pin_shared2["version_id"], shared_v1);
    let r = c
        .get(format!("{}/versions/{pin_shared_version}/blob", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("download pinned blob");
    let s = r.status();
    assert!(s.is_success(), "the pinned version is downloadable: {s}");
    let bytes = r.bytes().await.expect("bytes");
    assert_eq!(
        bytes.as_ref(),
        format!("item {shared}").as_bytes(),
        "the release's pinned bytes are the ones it pinned, not the new version"
    );
    // The replaced first version of the owned document is still there, too.
    let r = c
        .get(format!("{}/versions/{owned_v1_version}/blob", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("download owned v1");
    let s = r.status();
    assert!(s.is_success(), "a replaced version stays downloadable: {s}");
    let bytes = r.bytes().await.expect("bytes");
    assert_eq!(bytes.as_ref(), b"bearing datasheet v1");

    // ── Moving the shared document keeps its links ───────────────────────────────────
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{shared}"),
        &token,
        Some(json!({ "folder_id": other_folder })),
    )
    .await;
    assert!(s.is_success(), "move the shared document: {s} {v}");
    let docs = documents(&c, &part_a).await;
    assert_eq!(docs.len(), 2, "the move kept A's link: {docs:?}");
    assert!(docs.iter().any(|d| d["document_id"] == shared));
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{shared}/where-used"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    assert_eq!(
        v["where_used"]["document_parts"]
            .as_array()
            .map(|a| a.len()),
        Some(2),
        "the move kept the where-used"
    );

    // ── A document a release pinned cannot be deleted alone ──────────────────────────
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{shared}"),
        &token,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "the releases pin its versions: {s} {v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("pinned by a release"),
        "the refusal says why: {v}"
    );

    // ── Unlinking leaves the document and the other parts' links alone ───────────────
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{part_a}/document-links/{shared}"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "unlink from A: {s} {v}");
    let docs = documents(&c, &part_a).await;
    assert_eq!(docs.len(), 1, "A no longer links the document: {docs:?}");
    let docs_b = documents(&c, &part_b).await;
    assert_eq!(docs_b.len(), 1, "B still links it");
    assert_eq!(docs_b[0]["document_id"], shared);
    // Unlinking again is a 404.
    let (s, _) = send(
        &c,
        Method::DELETE,
        &format!("/items/{part_a}/document-links/{shared}"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // ── A document cannot own or link a document ─────────────────────────────────────
    let (s, blob) = upload(&c, &token, b"nested document".to_vec()).await;
    assert!(s.is_success(), "upload the nested bytes: {s}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{owned}/documents"),
        &token,
        Some(json!({ "filename": "nested.pdf", "sha256": blob["blob"]["sha256"] })),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a document cannot own a document: {s} {v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{owned}/document-links"),
        &token,
        Some(json!({ "document_id": shared })),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a document cannot link a document: {s} {v}"
    );

    // ── Moving the part takes its owned documents with it ────────────────────────────
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{part_a}"),
        &token,
        Some(json!({ "folder_id": other_folder })),
    )
    .await;
    assert!(s.is_success(), "move part A: {s} {v}");
    let (_, detail) = send(&c, Method::GET, &format!("/items/{owned}"), &token, None).await;
    assert_eq!(
        detail["item"]["folder_id"],
        json!(other_folder),
        "the owned document moved with the part"
    );

    // ── A document of another organization is not linkable ───────────────────────────
    // An id that exists nowhere is a 404.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_b}/document-links"),
        &token,
        Some(json!({ "document_id": uuid::Uuid::new_v4() })),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "an id that does not exist: {v}"
    );
    // A real item of another organization is a 404 too, seen as missing.
    if let Ok(other) = std::env::var("PDM_E2E_OTHER_ORG_TOKEN") {
        let (s, v) = send(
            &c,
            Method::POST,
            "/projects",
            &other,
            Some(json!({ "name": format!("doc-other-{stamp}") })),
        )
        .await;
        assert!(s.is_success(), "the other organization's project: {s} {v}");
        let other_project = v["project"]["id"].as_str().expect("project id").to_string();
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/projects/{other_project}/items"),
            &other,
            Some(json!({ "description": "Another organization's document" })),
        )
        .await;
        assert!(s.is_success(), "the other organization's item: {s} {v}");
        let other_item = v["item"]["id"].as_str().expect("item id").to_string();
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/items/{part_b}/document-links"),
            &token,
            Some(json!({ "document_id": other_item })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "another organization's item is not linkable: {v}"
        );
        // And the other organization cannot read this part's file list either.
        let (s, _) = send(
            &c,
            Method::GET,
            &format!("/items/{part_b}/documents"),
            &other,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "another organization: {s}");
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is skipped");
    }

    // ── Viewers read the file list but do not change it ──────────────────────────────
    let viewer = user_with_role(&c, &stamp.to_string(), "viewer").await;
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/{part_b}/documents"),
        &viewer,
        None,
    )
    .await;
    assert!(s.is_success(), "a viewer reads the file list");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_b}/documents"),
        &viewer,
        Some(json!({ "filename": "x.pdf", "sha256": owned_sha })),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "a viewer does not upload documents: {v}"
    );

    // ── An archived document is out of the file list and out of the pins ─────────────
    let (part_c, _cv) = item_with_version(&c, &project, None, "Part C").await;
    let (s, blob) = upload(&c, &token, b"archived datasheet".to_vec()).await;
    assert!(s.is_success(), "upload the archived document: {s}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_c}/documents"),
        &token,
        Some(json!({ "filename": "old-datasheet.pdf", "sha256": blob["blob"]["sha256"] })),
    )
    .await;
    assert!(s.is_success(), "create the document: {s} {v}");
    let archived_doc = v["document"]["document_id"]
        .as_str()
        .expect("document id")
        .to_string();
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/items/{archived_doc}/archive"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "archive the document: {s} {v}");
    let docs = documents(&c, &part_c).await;
    assert!(
        docs.is_empty(),
        "an archived document is hidden from the file list: {docs:?}"
    );
    // A release of the part pins nothing: the archived document is not pinned.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part_c}/release"),
        &token,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "release part C: {s} {v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{part_c}/revisions"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let pinned_c = v["revisions"]
        .as_array()
        .and_then(|a| a.last())
        .and_then(|r| r["documents"].as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        pinned_c.is_empty(),
        "the archived document is not pinned: {pinned_c:?}"
    );
    // The part can still delete the archived document it owns.
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{part_c}/documents/{archived_doc}"),
        &token,
        None,
    )
    .await;
    assert!(
        s.is_success(),
        "an archived owned document is deleted like any other: {s} {v}"
    );
    let (s, v) = send(&c, Method::DELETE, &format!("/items/{part_c}"), &token, None).await;
    assert!(s.is_success(), "delete part C: {s} {v}");

    // ── Approving a release request pins the documents the approver saw ──────────────
    // The gated steps run in a task: the gate goes back off even if a step fails (a later run
    // on this database would otherwise start gated). The task's own assertion messages print
    // above when it fails.
    set_release_gate(&c, true).await;
    let task_c = c.clone();
    let task_part_b = part_b.clone();
    let task_shared = shared.clone();
    let task_shared_v2 = shared_v2.clone();
    let task_token = token.clone();
    let flow = tokio::spawn(async move {
        let c = task_c;
        let part_b = task_part_b;
        let shared = task_shared;
        let shared_v2 = task_shared_v2;
        let token = task_token;
        // A new version of B: the section above released B's v1, and one version gets one
        // production release. The gated request asks for the new head.
        checkin(&c, &part_b, b"part b rev 2", "part-b-v2.step").await;
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/items/{part_b}/release"),
            &token,
            Some(json!({})),
        )
        .await;
        assert!(s.is_success(), "gated release of B: {s} {v}");
        assert_eq!(v["status"], json!("pending_approval"), "{v}");
        let request = v["approval_request"]["id"]
            .as_str()
            .expect("request id")
            .to_string();
        // The request stores the documents it would pin: B links the shared document at v2.
        let (s, v) = send(
            &c,
            Method::GET,
            "/approvals?status=pending&limit=100",
            &token,
            None,
        )
        .await;
        assert!(s.is_success());
        let row = v["approvals"]
            .as_array()
            .expect("approvals")
            .iter()
            .find(|a| a["id"] == json!(request))
            .cloned()
            .expect("the pending request");
        let stored_docs = row["release_documents"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            stored_docs.len(),
            1,
            "the request stores what it pins: {row}"
        );
        assert_eq!(stored_docs[0]["document_id"], json!(shared));
        assert_eq!(stored_docs[0]["seq"], 2, "at the version the request saw");
        // A document checked in after the request refuses the approve.
        let shared_v3 =
            checkin(&c, &shared, b"m6 insert datasheet rev C", "m6-datasheet.pdf").await;
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/approvals/{request}/decide"),
            &token,
            Some(json!({ "decision": "approve" })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::CONFLICT,
            "approve after a document change: {s} {v}"
        );
        assert_eq!(
            v["error"]["reason"],
            json!("release_documents_changed"),
            "{v}"
        );
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains(&format!("part-{shared}.step")),
            "the refusal names the document's file: {v}"
        );
        let (s, v) = send(
            &c,
            Method::GET,
            "/approvals?status=pending&limit=100",
            &token,
            None,
        )
        .await;
        assert!(s.is_success());
        assert!(
            v["approvals"]
                .as_array()
                .expect("approvals")
                .iter()
                .any(|a| a["id"] == json!(request)),
            "the request is still pending after the refusal"
        );
        // Reject it, ask again: the new request approves and pins the new head.
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/approvals/{request}/decide"),
            &token,
            Some(json!({ "decision": "reject" })),
        )
        .await;
        assert!(s.is_success(), "reject: {s} {v}");
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/items/{part_b}/release"),
            &token,
            Some(json!({})),
        )
        .await;
        assert!(s.is_success(), "second gated release: {s} {v}");
        let request2 = v["approval_request"]["id"]
            .as_str()
            .expect("request id")
            .to_string();
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/approvals/{request2}/decide"),
            &token,
            Some(json!({ "decision": "approve" })),
        )
        .await;
        assert!(s.is_success(), "approve again: {s} {v}");
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/items/{part_b}/revisions"),
            &token,
            None,
        )
        .await;
        assert!(s.is_success());
        let pinned_b2 = v["revisions"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(|r| r["documents"].as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(pinned_b2.len(), 1, "{pinned_b2:?}");
        assert_eq!(pinned_b2[0]["document_id"], json!(shared));
        assert_eq!(
            pinned_b2[0]["seq"], 3,
            "the approval pins the document's head at approval"
        );
        assert_ne!(shared_v3, shared_v2, "sanity: the check-in made a new version");
    })
    .await;
    // The gate goes back off even if the task above panicked: a later run on this database
    // would otherwise start gated.
    set_release_gate(&c, false).await;
    flow.expect("the approval flow failed (its assertion printed above)");

    // ── Deleting the part takes its owned documents and its links with it ────────────
    // But not while one of them is checked out: the cascade would delete the checkout.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{owned}/checkout"),
        &token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout the owned document: {s} {v}");
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{part_a}"),
        &token,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "a checked-out document refuses the part's delete: {s} {v}"
    );
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{owned}/checkout"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "end the document's checkout: {s} {v}");
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{part_a}"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "delete part A: {s} {v}");
    let (s, _) = send(&c, Method::GET, &format!("/items/{owned}"), &token, None).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "the owned document went with the part"
    );
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{shared}/where-used"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success());
    let parts = v["where_used"]["document_parts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(parts.len(), 1, "only B still uses the document: {parts:?}");
    assert_eq!(parts[0]["item_id"], part_b);
}
