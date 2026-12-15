//! End-to-end check of the impact view and the re-link (issue #184): what a rename, a move or a
//! new version affects, and pointing the users of an old version at a new one — all at once, one
//! by one, or picked.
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
//!   1. `GET /items/{id}/impact` lists the assembly (with the version it pins, its kind and its
//!      occurrences), the empty manufacturing lists, and the link held by name.
//!   2. `?op=revise` breaks the assemblies that pin the head; `?op=rename` breaks nothing;
//!      `?op=move` breaks the links held by name; an unknown op is refused.
//!   3. A new version of the part, then `POST /items/{id}/relink`: the assembly gets a new
//!      revision whose references point at the new version, with its audit row.
//!   4. Re-link one by one and picked; a second call skips what is up to date.
//!   5. A checked-out, a released and an archived user are skipped, each with its reason; a
//!      target older than a pinned version is skipped as newer_pinned.
//!   6. A wrong `item_ids` entry, an empty list and a foreign `to_version_id` are refused.
//!   7. Renaming the part (PUT with part_number) keeps the references intact; a duplicate and a
//!      blank number are refused.
//!   8. A viewer reads the impact but may not re-link; the capabilities list both features.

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

async fn create_user(client: &Client, email: &str, role: &str) -> String {
    let r = client
        .post(format!("{}/users", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "email": email, "display_name": "Impact Test", "role": role }))
        .send()
        .await
        .expect("POST /users");
    assert!(r.status().is_success(), "create user {email}: {}", r.status());
    let user_id = r.json::<Value>().await.expect("user JSON")["user"]["id"]
        .as_str()
        .expect("user id")
        .to_string();
    let r = client
        .post(format!("{}/users/{user_id}/tokens", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": "e2e" }))
        .send()
        .await
        .expect("POST tokens");
    assert!(r.status().is_success(), "create token: {}", r.status());
    r.json::<Value>().await.expect("token JSON")["token"].as_str().expect("token").to_string()
}

async fn new_item(client: &Client, token: &str, project_id: &str, body: Value) -> String {
    let r = client
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("create item");
    assert!(r.status().is_success(), "create item: {}", r.status());
    r.json::<Value>().await.expect("item JSON")["item"]["id"].as_str().expect("item id").to_string()
}

async fn upload(client: &Client, token: &str, bytes: &[u8]) -> String {
    let r = client
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    let sha = r.json::<Value>().await.expect("blob JSON")["blob"]["sha256"].as_str().expect("sha").to_string();
    assert_eq!(sha, sha256_hex(bytes));
    sha
}

async fn checkout(client: &Client, token: &str, item_id: &str) {
    let r = client
        .post(format!("{}/items/{item_id}/checkout", base()))
        .bearer_auth(token)
        .json(&json!({ "workstation": "e2e-impact" }))
        .send()
        .await
        .expect("checkout");
    assert_eq!(r.status(), StatusCode::OK, "checkout");
}

/// Checks in `sha`, optionally with references, unresolved references, a base and a new major
/// version. Returns the status, the body and the new version id.
async fn checkin(
    client: &Client,
    token: &str,
    item_id: &str,
    sha: &str,
    body_extra: Value,
) -> (StatusCode, Value, Option<String>) {
    let mut body = json!({ "sha256": sha, "workstation": "e2e-impact" });
    if let Some(obj) = body_extra.as_object() {
        for (k, v) in obj {
            body[k] = v.clone();
        }
    }
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("checkin");
    let status = r.status();
    let v = r.json::<Value>().await.unwrap_or(Value::Null);
    let vid = v["version"]["id"].as_str().map(str::to_string);
    (status, v, vid)
}

async fn get_json(client: &Client, token: &str, path: &str) -> (StatusCode, Value) {
    let r = client.get(format!("{}{path}", base())).bearer_auth(token).send().await.expect("GET");
    let status = r.status();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

async fn post_json(client: &Client, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let r = client
        .post(format!("{}{path}", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("POST");
    let status = r.status();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

async fn put_json(client: &Client, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let r = client
        .put(format!("{}{path}", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("PUT");
    let status = r.status();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

#[tokio::test]
#[ignore]
async fn e2e_impact_view_and_relink() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(30)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();
    let token = create_user(&client, &format!("impact-{u}@test.dev"), "editor").await;
    let viewer = create_user(&client, &format!("impact-view-{u}@test.dev"), "viewer").await;

    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin)
        .json(&json!({ "name": format!("Impact-{u}") }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "create project: {}", r.status());
    let project_id = r.json::<Value>().await.expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    // The part and its users. Every file name is unique in the project.
    let part_file = format!("pin-{u}.sc");
    let part = new_item(&client, &token, &project_id, json!({ "description": "E2E impact pin", "classification": "BE" })).await;
    let assembly = new_item(&client, &token, &project_id, json!({ "description": "E2E impact assembly", "classification": "BE" })).await;
    let assembly2 = new_item(&client, &token, &project_id, json!({ "description": "E2E impact assembly 2", "classification": "BE" })).await;
    let assembly3 = new_item(&client, &token, &project_id, json!({ "description": "E2E impact assembly 3", "classification": "BE" })).await;

    // 1. The part has one version; the assembly uses it twice as a model and holds a link by
    // name to it.
    checkout(&client, &token, &part).await;
    let (s, v, ver_p1) = checkin(&client, &token, &part,
        &upload(&client, &token, b"impact part v1").await,
        json!({ "base_version": null, "filename": part_file })).await;
    assert!(s.is_success(), "check in the part: {s} {v}");
    let ver_p1 = ver_p1.expect("version id");

    let held_name = format!("Parts/{part_file}");
    checkout(&client, &token, &assembly).await;
    let (s, v, ver_a1) = checkin(&client, &token, &assembly,
        &upload(&client, &token, b"impact assembly v1").await,
        json!({
            "base_version": null,
            "filename": format!("asm-{u}.sc"),
            "references": [{ "version_id": ver_p1, "occurrences": 2, "kind": "model" }],
            "unresolved_references": [{ "name": held_name, "kind": "model" }],
        })).await;
    assert!(s.is_success(), "check in the assembly: {s} {v}");
    let ver_a1 = ver_a1.expect("assembly version id");

    // 1. The impact view: the assembly, the version it pins, and the link held by name.
    let (s, v) = get_json(&client, &token, &format!("/items/{part}/impact")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let asm = v["impact"]["assemblies"].as_array().expect("assemblies");
    assert_eq!(asm.len(), 1, "{v}");
    assert_eq!(asm[0]["item_id"], assembly.as_str(), "{v}");
    assert_eq!(asm[0]["version_id"], ver_a1.as_str(), "{v}");
    assert_eq!(asm[0]["version"], 1, "{v}");
    assert_eq!(asm[0]["uses_version_id"], ver_p1.as_str(), "{v}");
    assert_eq!(asm[0]["uses_version"], 1, "{v}");
    assert_eq!(asm[0]["kind"], "model", "{v}");
    assert_eq!(asm[0]["occurrences"], 2, "{v}");
    assert_eq!(asm[0]["released"], false, "{v}");
    assert_eq!(asm[0]["locked"], false, "{v}");
    for empty in ["nc_programs", "nests", "production_jobs", "document_parts"] {
        assert_eq!(v["impact"][empty], json!([]), "{empty} is empty: {v}");
    }
    let unresolved = v["impact"]["unresolved_references"].as_array().expect("unresolved");
    assert_eq!(unresolved.len(), 1, "{v}");
    assert_eq!(unresolved[0]["name"], held_name.as_str(), "{v}");
    assert_eq!(unresolved[0]["item_id"], assembly.as_str(), "{v}");
    assert_eq!(v["limit"], 200, "{v}");

    // 2. The breaks of each operation.
    let (s, v) = get_json(&client, &token, &format!("/items/{part}/impact?op=revise")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let breaks = v["breaks"].as_array().expect("breaks");
    assert_eq!(breaks.len(), 1, "{v}");
    assert_eq!(breaks[0]["kind"], "assembly", "{v}");
    assert_eq!(breaks[0]["item_id"], assembly.as_str(), "{v}");
    assert_eq!(breaks[0]["uses_version"], 1, "{v}");
    let (s, v) = get_json(&client, &token, &format!("/items/{part}/impact?op=rename")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["breaks"], json!([]), "a part-number rename breaks nothing: {v}");
    let (s, v) = get_json(&client, &token, &format!("/items/{part}/impact?op=move")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let breaks = v["breaks"].as_array().expect("breaks");
    assert_eq!(breaks.len(), 1, "{v}");
    assert_eq!(breaks[0]["kind"], "unresolved_reference", "{v}");
    assert_eq!(breaks[0]["name"], held_name.as_str(), "{v}");
    let (s, v) = get_json(&client, &token, &format!("/items/{part}/impact?op=delete")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an unknown op: {v}");

    // 3. A new version of the part, then re-link every user at once.
    checkout(&client, &token, &part).await;
    let (s, v, ver_p2) = checkin(&client, &token, &part,
        &upload(&client, &token, b"impact part v2").await,
        json!({ "base_version": 1, "new_version": true })).await;
    assert!(s.is_success(), "check in the part v2: {s} {v}");
    let ver_p2 = ver_p2.expect("version id");
    assert_eq!(v["version"]["version"], 2, "{v}");

    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "re-link all: {s} {v}");
    assert_eq!(v["target"]["version_id"], ver_p2.as_str(), "{v}");
    let done = v["relinked"].as_array().expect("relinked");
    assert_eq!(done.len(), 1, "{v}");
    assert_eq!(done[0]["item_id"], assembly.as_str(), "{v}");
    assert_eq!(done[0]["from_version_id"], ver_a1.as_str(), "{v}");
    assert_eq!(done[0]["from_seq"], 1, "{v}");
    assert_eq!(done[0]["seq"], 2, "the new revision is seq 2: {v}");
    let new_asm = done[0]["version_id"].as_str().expect("new version id").to_string();
    assert!(v["skipped"].as_array().unwrap().is_empty(), "{v}");

    // The new revision: the same bytes as a revision of v1, the references point at v2.
    let (s, v) = get_json(&client, &token, &format!("/versions/{new_asm}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["version"]["seq"], 2, "{v}");
    assert_eq!(v["version"]["version"], 1, "still major version 1: {v}");
    assert_eq!(v["version"]["revision"], 2, "{v}");
    assert!(v["version"]["commit_message"].as_str().unwrap_or("").contains("Re-linked"), "{v}");
    assert_eq!(v["version"]["sha256"], sha256_hex(b"impact assembly v1"), "the same bytes: {v}");
    let (s, v) = get_json(&client, &token, &format!("/versions/{new_asm}/references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    assert_eq!(v["references"][0]["version_id"], ver_p2.as_str(), "the reference points at v2: {v}");
    assert_eq!(v["references"][0]["occurrences"], 2, "{v}");
    assert_eq!(v["references"][0]["kind"], "model", "{v}");
    // The unresolved references carry over: the bytes do not change.
    let (s, v) = get_json(&client, &token, &format!("/versions/{new_asm}/unresolved-references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unresolved_references"][0]["name"], held_name.as_str(), "{v}");
    // The old version is untouched.
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_a1}/references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["references"][0]["version_id"], ver_p1.as_str(), "the old version still pins v1: {v}");
    // The audit row names the change.
    let (s, v) = get_json(&client, &token, &format!("/audit?item={assembly}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let relinked = v["events"].as_array().expect("events")
        .iter().filter(|e| e["action"] == "item.relinked").count();
    assert_eq!(relinked, 1, "one audit row: {v}");

    // 4. One by one and picked: two more assemblies join, each in its own way.
    checkout(&client, &token, &assembly2).await;
    let (s, v, _) = checkin(&client, &token, &assembly2,
        &upload(&client, &token, b"impact assembly2 v1").await,
        json!({ "base_version": null, "filename": format!("asm2-{u}.sc"),
                 "references": [{ "version_id": ver_p1 }] })).await;
    assert!(s.is_success(), "check in assembly2: {s} {v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"),
        json!({ "item_ids": [assembly2] })).await;
    assert_eq!(s, StatusCode::OK, "re-link one: {s} {v}");
    assert_eq!(v["relinked"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v["relinked"][0]["item_id"], assembly2.as_str(), "{v}");

    checkout(&client, &token, &assembly3).await;
    let (s, v, _) = checkin(&client, &token, &assembly3,
        &upload(&client, &token, b"impact assembly3 v1").await,
        json!({ "base_version": null, "filename": format!("asm3-{u}.sc"),
                 "references": [{ "version_id": ver_p1 }] })).await;
    assert!(s.is_success(), "check in assembly3: {s} {v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"),
        json!({ "item_ids": [assembly3] })).await;
    assert_eq!(s, StatusCode::OK, "re-link picked: {s} {v}");
    assert_eq!(v["relinked"][0]["item_id"], assembly3.as_str(), "{v}");

    // A second call skips what is already up to date.
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["relinked"].as_array().map(Vec::len), Some(0), "nothing left to re-link: {v}");
    let skipped = v["skipped"].as_array().expect("skipped");
    assert_eq!(skipped.len(), 3, "{v}");
    for row in skipped {
        assert_eq!(row["reason"], "up_to_date", "{v}");
    }

    // 5. The skips: checked out, released, archived, and a target older than a pinned version.
    checkout(&client, &token, &assembly).await;
    checkout(&client, &token, &part).await;
    let (s, v, _) = checkin(&client, &token, &part,
        &upload(&client, &token, b"impact part v3").await,
        json!({ "base_version": 2, "new_version": true })).await;
    assert!(s.is_success(), "check in the part v3: {s} {v}");
    assert_eq!(v["version"]["version"], 3, "{v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let skipped = v["skipped"].as_array().expect("skipped");
    let checked_out = skipped.iter().find(|r| r["item_id"] == assembly.as_str()).expect("the checked-out assembly is skipped");
    assert_eq!(checked_out["reason"], "checked_out", "{v}");
    // The lease ends; the re-link then goes through.
    let r = client.delete(format!("{}/items/{}/checkout?workstation=e2e-impact", base(), assembly))
        .bearer_auth(&token).send().await.expect("DELETE checkout");
    assert_eq!(r.status(), StatusCode::OK, "undo checkout");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["relinked"].as_array().map(Vec::len), Some(1), "the assembly re-links now: {v}");

    // A released user is skipped: released parents move only through a change action.
    let r = client.post(format!("{}/items/{}/release", base(), assembly2))
        .bearer_auth(&token).json(&json!({})).send().await.expect("release");
    assert!(r.status().is_success(), "release assembly2: {}", r.status());
    checkout(&client, &token, &part).await;
    let (s, v, _) = checkin(&client, &token, &part,
        &upload(&client, &token, b"impact part v4").await,
        json!({ "base_version": 3, "new_version": true })).await;
    assert!(s.is_success(), "check in the part v4: {s} {v}");
    assert_eq!(v["version"]["version"], 4, "{v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let skipped = v["skipped"].as_array().expect("skipped");
    let released = skipped.iter().find(|r| r["item_id"] == assembly2.as_str()).expect("the released assembly is skipped");
    assert_eq!(released["reason"], "released", "{v}");

    // An archived user is skipped.
    let r = client.patch(format!("{}/items/{}/archive", base(), assembly3))
        .bearer_auth(&token).send().await.expect("archive");
    assert!(r.status().is_success(), "archive assembly3: {}", r.status());
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let skipped = v["skipped"].as_array().expect("skipped");
    let archived = skipped.iter().find(|r| r["item_id"] == assembly3.as_str()).expect("the archived assembly is skipped");
    assert_eq!(archived["reason"], "archived", "{v}");

    // A target older than a pinned version is refused a re-link: it would be a downgrade.
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"),
        json!({ "to_version_id": ver_p1, "item_ids": [assembly] })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["relinked"].as_array().map(Vec::len), Some(0), "{v}");
    assert_eq!(v["skipped"][0]["reason"], "newer_pinned", "{v}");

    // 6. Bad requests are refused before anything is written.
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"),
        json!({ "item_ids": [uuid::Uuid::new_v4()] })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "an unknown item: {v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"), json!({ "item_ids": [] })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "an empty list: {v}");
    let (s, v) = post_json(&client, &token, &format!("/items/{part}/relink"),
        json!({ "to_version_id": ver_a1 })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a version of another item: {v}");

    // 7. The rename keeps the references intact: they name versions, not the part number.
    let renamed = format!("RENAMED-{u}");
    let (s, v) = put_json(&client, &token, &format!("/items/{part}"),
        json!({ "part_number": renamed })).await;
    assert_eq!(s, StatusCode::OK, "rename: {s} {v}");
    assert_eq!(v["item"]["part_number"], renamed.as_str(), "{v}");
    let (s, v) = get_json(&client, &token, &format!("/versions/{new_asm}/references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["references"][0]["item_number"], renamed.as_str(), "the reference still names the part: {v}");
    // A number another item holds is a conflict; a blank one is refused.
    let (s, v) = put_json(&client, &token, &format!("/items/{assembly}"),
        json!({ "part_number": renamed })).await;
    assert_eq!(s, StatusCode::CONFLICT, "a duplicate number: {s} {v}");
    let (s, v) = put_json(&client, &token, &format!("/items/{assembly}"),
        json!({ "part_number": "   " })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a blank number: {s} {v}");

    // 8. A viewer reads the impact but may not re-link; the capabilities list both features.
    let (s, _) = get_json(&client, &viewer, &format!("/items/{part}/impact")).await;
    assert_eq!(s, StatusCode::OK, "a viewer reads the impact: {s}");
    let (s, _) = post_json(&client, &viewer, &format!("/items/{part}/relink"), json!({})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer may not re-link: {s}");
    let (s, v) = get_json(&client, &token, "/capabilities").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for feature in ["item_impact", "item_relink"] {
        assert!(v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == feature)), "{feature}: {v}");
    }

    // The project with its items goes as one (a used part cannot be deleted alone).
    let r = client
        .delete(format!("{}/projects/{project_id}", base()))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("DELETE project");
    assert!(r.status().is_success(), "delete the project: {}", r.status());
}