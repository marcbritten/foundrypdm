//! End-to-end checks of item lookups by id, project item counts, and the part number in
//! the detail of item events.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_OTHER_ORG_TOKEN  (an editor of a second organization; the cross-organization
//!                             checks are left out without it)
//!
//! Run against a disposable server, never one people use: it creates projects, items,
//! approval requests and sheet metal settings.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

fn enabled() -> bool {
    if std::env::var("PDM_E2E").ok().as_deref() == Some("1") {
        return true;
    }
    eprintln!("PDM_E2E not set; skipping");
    false
}

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Send a request; returns the status and the JSON body (`Null` when there is none).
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

/// A new project; returns its id.
async fn project(c: &Client, token: &str, name: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": name })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

/// A new item in `project`; returns (item id, part number).
async fn item(c: &Client, token: &str, project: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": "data lookups test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    (
        v["item"]["id"].as_str().expect("item id").to_string(),
        v["item"]["part_number"]
            .as_str()
            .expect("part number")
            .to_string(),
    )
}

async fn ok(c: &Client, method: Method, path: &str, token: &str, body: Option<Value>) -> Value {
    let (s, v) = send(c, method.clone(), path, token, body).await;
    assert!(s.is_success(), "{method} {path}: {s} {v}");
    v
}

/// The ids in an `{ items: [...] }` answer.
fn item_ids(v: &Value) -> BTreeSet<String> {
    v["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|it| it["id"].as_str().expect("id").to_string())
        .collect()
}

#[tokio::test]
#[ignore]
async fn e2e_item_events_name_the_part() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let p = project(&c, &admin, &format!("events-{key}")).await;
    let (it, pn) = item(&c, &admin, &p).await;

    // Events that recorded no part number before: lock, check-in, undo lock, edit,
    // comment and sheet metal settings.
    ok(
        &c,
        Method::POST,
        &format!("/items/{it}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(&admin)
        .header("Content-Type", "application/octet-stream")
        .body(format!("data lookups {it}").into_bytes())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "upload: {}", r.status());
    let blob: Value = r.json().await.expect("blob");
    ok(
        &c,
        Method::POST,
        &format!("/items/{it}/checkin"),
        &admin,
        Some(json!({ "sha256": blob["blob"]["sha256"], "filename": format!("part-{it}.step") })),
    )
    .await;
    ok(
        &c,
        Method::POST,
        &format!("/items/{it}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    ok(
        &c,
        Method::DELETE,
        &format!("/items/{it}/checkout"),
        &admin,
        None,
    )
    .await;
    ok(
        &c,
        Method::PUT,
        &format!("/items/{it}"),
        &admin,
        Some(json!({ "description": "changed" })),
    )
    .await;
    ok(
        &c,
        Method::POST,
        &format!("/items/{it}/comments"),
        &admin,
        Some(json!({ "body": "looks right" })),
    )
    .await;
    ok(
        &c,
        Method::POST,
        &format!("/items/{it}/sheet-metal"),
        &admin,
        Some(json!({ "material": "steel", "thickness_mm": 2.0 })),
    )
    .await;

    let events = ok(&c, Method::GET, &format!("/audit?item={it}"), &admin, None).await;
    let events = events["events"].as_array().expect("events").clone();
    let actions: BTreeSet<&str> = events
        .iter()
        .map(|e| e["action"].as_str().unwrap_or(""))
        .collect();
    for want in [
        "item.created",
        "item.checkout",
        "item.checkin",
        "item.undo_checkout",
        "item.updated",
        "item.comment",
        "item.sheet_metal",
    ] {
        assert!(actions.contains(want), "{want} recorded: {actions:?}");
    }
    for e in &events {
        assert_eq!(
            e["detail"]["part_number"].as_str(),
            Some(pn.as_str()),
            "{} names the part: {}",
            e["action"],
            e["detail"]
        );
    }
    // A check-in keeps its own detail next to the part number.
    let checkin = events
        .iter()
        .find(|e| e["action"] == "item.checkin")
        .expect("check-in event");
    assert_eq!(checkin["detail"]["version_seq"], 1);

    // An approval event names its item in detail.item_id and now has the part number too.
    let req = ok(
        &c,
        Method::POST,
        "/approvals",
        &admin,
        Some(json!({ "item_id": it })),
    )
    .await;
    let rid = req["approval_request"]["id"]
        .as_str()
        .expect("approval request id")
        .to_string();
    ok(
        &c,
        Method::POST,
        &format!("/approvals/{rid}/decide"),
        &admin,
        Some(json!({ "decision": "reject", "note": "not yet" })),
    )
    .await;
    let events = ok(&c, Method::GET, &format!("/audit?item={rid}"), &admin, None).await;
    let reject = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .find(|e| e["action"] == "approval.reject")
        .cloned()
        .expect("approval.reject recorded");
    assert_eq!(reject["detail"]["item_id"], it.as_str());
    assert_eq!(reject["detail"]["part_number"], pn.as_str());
}

#[tokio::test]
#[ignore]
async fn e2e_project_item_counts_come_in_one_answer() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let full = project(&c, &admin, &format!("counts-full-{key}")).await;
    let empty = project(&c, &admin, &format!("counts-empty-{key}")).await;
    let mut archived = String::new();
    for _ in 0..3 {
        archived = item(&c, &admin, &full).await.0;
    }
    ok(
        &c,
        Method::PATCH,
        &format!("/items/{archived}/archive"),
        &admin,
        None,
    )
    .await;

    let v = ok(&c, Method::GET, "/projects/item-counts", &admin, None).await;
    assert_eq!(
        v["item_counts"][&full], 3,
        "archived items count, as before: {v}"
    );
    assert_eq!(v["item_counts"][&empty], 0, "an empty project has 0: {v}");
    // The answer matches the per-project total the portal asked for before.
    let old = ok(
        &c,
        Method::GET,
        &format!("/projects/{full}/items?limit=1&include_archived=true"),
        &admin,
        None,
    )
    .await;
    assert_eq!(old["total"], v["item_counts"][&full]);

    if let Some(other) = other_org_token() {
        let v = ok(&c, Method::GET, "/projects/item-counts", &other, None).await;
        let counts = v["item_counts"].as_object().expect("item_counts");
        assert!(
            !counts.contains_key(&full) && !counts.contains_key(&empty),
            "another organization sees none of these projects"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; cross-organization check left out");
    }
}

#[tokio::test]
#[ignore]
async fn e2e_items_are_looked_up_by_id() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let p = project(&c, &admin, &format!("lookup-{key}")).await;
    let (live, live_pn) = item(&c, &admin, &p).await;
    let (gone, _) = item(&c, &admin, &p).await;
    ok(
        &c,
        Method::PATCH,
        &format!("/items/{gone}/archive"),
        &admin,
        None,
    )
    .await;
    let nobody = uuid::Uuid::new_v4().to_string();

    let v = ok(
        &c,
        Method::GET,
        &format!("/items/lookup?ids={live},{gone},{nobody},{live}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(
        item_ids(&v),
        BTreeSet::from([live.clone(), gone.clone()]),
        "archived items are found, unknown ids are left out: {v}"
    );
    let found = v["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|it| it["id"] == live.as_str())
        .cloned()
        .expect("live item");
    assert_eq!(found["part_number"], live_pn.as_str());
    assert!(
        found.get("head_version_seq").is_some(),
        "a full item summary"
    );

    let v = ok(&c, Method::GET, "/items/lookup?ids=", &admin, None).await;
    assert!(item_ids(&v).is_empty(), "no ids, no items");

    let many: Vec<String> = (0..101).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/lookup?ids={}", many.join(",")),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "more than 100 ids");
    let (s, _) = send(&c, Method::GET, "/items/lookup?ids=nope", &admin, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an id that is not a UUID");

    if let Some(other) = other_org_token() {
        let theirs = project(&c, &other, &format!("lookup-other-{key}")).await;
        let (their_item, _) = item(&c, &other, &theirs).await;
        let v = ok(
            &c,
            Method::GET,
            &format!("/items/lookup?ids={live},{their_item}"),
            &admin,
            None,
        )
        .await;
        assert_eq!(
            item_ids(&v),
            BTreeSet::from([live.clone()]),
            "another organization's item is left out"
        );
        let v = ok(
            &c,
            Method::GET,
            &format!("/items/lookup?ids={live},{gone}"),
            &other,
            None,
        )
        .await;
        assert!(
            item_ids(&v).is_empty(),
            "another organization finds none of ours"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; cross-organization checks left out");
    }
}
