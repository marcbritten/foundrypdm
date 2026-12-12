//! End-to-end check for item properties: an editor sets and deletes one, each change is in the
//! audit trail, and a delete reaches the live stream.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin's API token (`pdm-cli create-token`)
//!   cargo test -p pdm-server --test e2e_item_properties -- --ignored
//!
//! Run against a disposable server, never one people use: it creates users, a project and an item.

mod common;

use common::{admin_token, client, enabled, error_message, random_id, send, user_with_role};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn base() -> String {
    common::base()
}

/// One event of the live stream: its JSON data.
#[derive(Debug)]
struct Sse {
    data: Value,
}

/// Reads events off an open stream.
struct Events {
    resp: Response,
    buf: String,
}

impl Events {
    async fn open(client: &Client, token: &str, since: Option<i64>) -> Events {
        let url = match since {
            Some(s) => format!("{}/events/stream?since={s}", base()),
            None => format!("{}/events/stream", base()),
        };
        let resp = client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .expect("GET /events/stream");
        assert_eq!(resp.status(), StatusCode::OK, "stream status");
        Events {
            resp,
            buf: String::new(),
        }
    }

    /// The next event within `limit`; `None` on timeout or when the stream ends.
    async fn next(&mut self, limit: Duration) -> Option<Sse> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(i) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..i + 2).collect();
                let mut data = String::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.trim());
                    }
                }
                if block.lines().all(|l| l.is_empty() || l.starts_with(':')) {
                    continue; // heartbeat comment
                }
                let data = serde_json::from_str(&data).unwrap_or(Value::Null);
                return Some(Sse { data });
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match tokio::time::timeout(left, self.resp.chunk()).await {
                Ok(Ok(Some(bytes))) => self.buf.push_str(&String::from_utf8_lossy(&bytes)),
                _ => return None,
            }
        }
    }

    /// Skip events until one matches, within `limit`.
    async fn until(&mut self, limit: Duration, want: impl Fn(&Sse) -> bool) -> Option<Sse> {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let ev = self.next(left).await?;
            if want(&ev) {
                return Some(ev);
            }
        }
    }
}

/// The audit events of one item with `action`, oldest id first.
async fn audit_events(c: &Client, item: &str, action: &str) -> Vec<Value> {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/audit?item={item}&limit=50"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "GET /audit: {s}");
    let mut out: Vec<Value> = v["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["action"] == action)
        .cloned()
        .collect();
    out.sort_by_key(|e| e["id"].as_i64().unwrap_or(0));
    out
}

#[tokio::test]
#[ignore = "needs PDM_E2E=1 and a disposable server"]
async fn e2e_property_delete_and_audit() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();

    // 1. Admin makes a project and an item in it.
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &admin,
        Some(json!({ "name": format!("property-delete-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &admin,
        Some(json!({ "description": "property delete test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let path = format!("/items/{item}/properties/material");

    // 2. A viewer, an operator and an editor.
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;
    let (_, operator) = user_with_role(&c, &key, "operator").await;
    let (_, editor) = user_with_role(&c, &key, "editor").await;

    // 3. Only the editor may set the property.
    let set = json!({ "value": "oak", "value_type": "text" });
    let (s, _) = send(&c, Method::PUT, &path, &viewer, Some(set.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "viewer may not set");
    let (s, _) = send(&c, Method::PUT, &path, &operator, Some(set.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "operator may not set");
    let (s, v) = send(&c, Method::PUT, &path, &editor, Some(set)).await;
    assert_eq!(s, StatusCode::OK, "editor sets: {v}");

    // 4. One set event, with no old value.
    let sets = audit_events(&c, &item, "item.property_set").await;
    assert_eq!(sets.len(), 1, "one property_set event");
    let d = &sets[0]["detail"];
    assert_eq!(d["key"], "material");
    assert!(d["old_value"].is_null(), "new key has no old value");
    assert_eq!(d["new_value"], "oak");
    assert_eq!(d["value_type"], "text");

    // 5. The same value again changes nothing and records nothing.
    let (s, _) = send(
        &c,
        Method::PUT,
        &path,
        &editor,
        Some(json!({ "value": "oak", "value_type": "text" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "same value");
    assert_eq!(audit_events(&c, &item, "item.property_set").await.len(), 1);

    // 6. A new value records a second event with the old value.
    let (s, _) = send(
        &c,
        Method::PUT,
        &path,
        &editor,
        Some(json!({ "value": "ash", "value_type": "text" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "new value");
    let sets = audit_events(&c, &item, "item.property_set").await;
    assert_eq!(sets.len(), 2, "two property_set events");
    let newest = sets.last().expect("newest event");
    assert_eq!(newest["detail"]["old_value"], "oak");
    assert_eq!(newest["detail"]["new_value"], "ash");

    // 7. The same value with a new value type records one event.
    let (s, _) = send(
        &c,
        Method::PUT,
        &path,
        &editor,
        Some(json!({ "value": "ash", "value_type": "string" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "same value, new type");
    let sets = audit_events(&c, &item, "item.property_set").await;
    assert_eq!(sets.len(), 3, "three property_set events");
    let newest = sets.last().expect("newest event");
    assert_eq!(newest["detail"]["old_value"], "ash");
    assert_eq!(newest["detail"]["new_value"], "ash");
    assert_eq!(newest["detail"]["value_type"], "string");
    let newest_id = newest["id"].as_i64().expect("audit id");

    // 8. Open the stream after the newest event, so only later events arrive.
    let mut events = Events::open(&c, &admin, Some(newest_id)).await;

    // 9. Only an editor may delete the property.
    let (s, _) = send(&c, Method::DELETE, &path, &viewer, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "viewer may not delete");
    let (s, _) = send(&c, Method::DELETE, &path, &operator, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "operator may not delete");

    // 10. The editor deletes it and gets the removed row.
    let (s, v) = send(&c, Method::DELETE, &path, &editor, None).await;
    assert_eq!(s, StatusCode::OK, "editor deletes: {v}");
    assert_eq!(v["property"]["prop_key"], "material");
    assert_eq!(v["property"]["value"], "ash");

    // 11. The stream reports the delete for this item. An event about an item names the item as
    // its object.
    let seen = events
        .until(Duration::from_secs(20), |e| {
            e.data["action"] == "item.property_deleted"
                && e.data["object_type"] == "item"
                && e.data["object_id"].as_str() == Some(item.as_str())
        })
        .await;
    assert!(
        seen.is_some(),
        "property_deleted on the stream within 20 seconds"
    );

    // 12. The property is gone, and the audit trail keeps its last value.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/properties"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "list properties: {s}");
    let props = v["properties"].as_array().cloned().unwrap_or_default();
    assert!(
        props.iter().all(|p| p["prop_key"] != "material"),
        "material is gone"
    );
    let deleted = audit_events(&c, &item, "item.property_deleted").await;
    assert_eq!(deleted.len(), 1, "one property_deleted event");
    assert_eq!(deleted[0]["detail"]["key"], "material");
    assert_eq!(deleted[0]["detail"]["old_value"], "ash");

    // 13. A second delete finds nothing.
    let (s, v) = send(&c, Method::DELETE, &path, &editor, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "second delete");
    assert_eq!(v["error"]["code"], "not_found", "{}", error_message(&v));

    // 14. A random item has no such property.
    let (s, _) = send(
        &c,
        Method::DELETE,
        &format!("/items/{}/properties/material", random_id()),
        &editor,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "delete on an unknown item");
}

#[tokio::test]
#[ignore = "needs PDM_E2E=1 and a disposable server"]
async fn e2e_capabilities_list_property_delete() {
    if !enabled() {
        return;
    }
    let c = client();
    let r = c
        .get(format!("{}/capabilities", base()))
        .send()
        .await
        .expect("GET /capabilities");
    let s = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    assert!(s.is_success(), "GET /capabilities: {s}");
    let features = v["features"].as_array().cloned().unwrap_or_default();
    assert!(
        features.iter().any(|f| f == "property_delete"),
        "property_delete in {features:?}"
    );
}
