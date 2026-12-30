//! End-to-end check of the BOM types of SolidCraft in the release BOM. The tree is the test design of
//! `gate-logs/bom-types/designs.sh`. Each use has a type: normal, phantom, reference, purchased or
//! inseparable. Checks:
//!   1. The first level of the top version lists the counted rows, and `not_counted` lists the rest.
//!   2. The release writes the same lines, and its answer counts the counted rows (9).
//!   3. The flat list gives the counts of each type (bolt normal 19, bearing purchased 6, and so on).
//!   4. The CSV has a `bom_type` column, last, and counts only the counted rows.
//!   5. A check-in with bad `bom_types` gets 422, names the version, and makes no version.
//!   6. A release keeps the child releases as they stood at the release.
//!   7. Compare reports a change of the types of one child.
//!   8. The feed counts the counted rows, and the purchased setting changes `unreleased`.
//!   9. In `strict`, a purchased part refuses until the setting is on, and a reference never refuses.
//!  10. `GET /capabilities` lists `bom_types`. The settings go back to their defaults.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server, never one people use: it turns the release settings on and off,
//! and creates a project, items, versions and releases.

mod common;

use common::{admin_token, client, enabled, send, upload};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("release-bom-types-{stamp}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

async fn set_settings(c: &Client, check: &str, skip_purchased: bool) {
    let (s, v) = send(
        c,
        Method::PUT,
        "/settings/release-bom",
        &admin_token(),
        Some(json!({ "release_bom_check": check, "release_bom_skip_purchased": skip_purchased })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set the release BOM settings: {v}");
}

async fn new_item(c: &Client, project: &str, description: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &admin_token(),
        Some(json!({ "description": description, "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create item {description}: {s} {v}");
    v["item"]["id"].as_str().expect("item id").to_string()
}

/// Checks in a new version of `item`. `extra` holds the fields of the body (`references`,
/// `unresolved_references`, `own_bodies`). Returns the status and the answer. The checkout is
/// dropped in both cases.
async fn checkin_extra(c: &Client, item: &str, extra: Value) -> (StatusCode, Value) {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-bom-types" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    let (s, blob) = upload(c, &admin, format!("bom types {item}").into_bytes()).await;
    assert!(s.is_success(), "upload for {item}: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("bom-types-{item}.solvecraft"),
        "workstation": "e2e-bom-types",
    });
    let (s, it) = send(c, Method::GET, &format!("/items/{item}"), &admin, None).await;
    assert!(s.is_success(), "read {item}: {s} {it}");
    if let Some(seq) = it["head_version"]["seq"].as_i64() {
        body["base_version"] = json!(seq);
    }
    if let (Some(target), Some(fields)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in fields {
            target.insert(key.clone(), value.clone());
        }
    }
    let (s, v) = send(c, Method::POST, &format!("/items/{item}/checkin"), &admin, Some(body)).await;
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), &admin, None).await;
    (s, v)
}

/// Checks in a version that must succeed. Returns the version id.
async fn checkin_ok(c: &Client, item: &str, extra: Value) -> String {
    let (s, v) = checkin_extra(c, item, extra).await;
    assert!(s.is_success(), "check in {item}: {s} {v}");
    v["version"]["id"].as_str().expect("version id").to_string()
}

/// Releases the head of `item`. Returns the whole answer.
async fn release_item(c: &Client, item: &str) -> Value {
    let (s, v) = send(c, Method::POST, &format!("/items/{item}/release"), &admin_token(), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "release {item}: {s} {v}");
    v
}

/// The lines of a BOM answer for one child version and type.
fn line_of<'a>(lines: &'a Value, version: &str, bom_type: &str) -> &'a Value {
    lines
        .as_array()
        .expect("lines array")
        .iter()
        .find(|l| l["child_version_id"] == version && l["bom_type"] == bom_type)
        .unwrap_or_else(|| panic!("a {bom_type} line for {version}: {lines}"))
}

async fn get_json(c: &Client, path: &str) -> Value {
    let (s, v) = send(c, Method::GET, path, &admin_token(), None).await;
    assert!(s.is_success(), "GET {path}: {s} {v}");
    v
}

/// The reference of a version that a check-in names, with its counts.
fn reference(version: &str, occurrences: i64, bom_types: Value) -> Value {
    json!({ "version_id": version, "occurrences": occurrences, "bom_types": bom_types })
}

#[tokio::test]
#[ignore]
async fn e2e_bom_types_first_level_flat_csv_and_release() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    set_settings(&c, "warn", false).await;
    let proj = project(&c, &admin).await;

    // The parts with no uses of their own.
    let mut plain = std::collections::BTreeMap::new();
    for name in ["bolt", "plate", "nut", "cover", "fixture", "gear", "tube", "bearing"] {
        let item = new_item(&c, &proj, &format!("BOM types {name}")).await;
        let version = checkin_ok(&c, &item, json!({})).await;
        plain.insert(name, (item, version));
    }
    let label_item = new_item(&c, &proj, "BOM types label").await;
    let label = checkin_ok(&c, &label_item, json!({ "own_bodies": true })).await;
    let v = |name: &str| plain[name].1.clone();

    // The assemblies, from the bottom up.
    let sub_n = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_n").await, json!({
        "references": [reference(&v("plate"), 1, Value::Null), reference(&v("bolt"), 2, Value::Null)]
    })).await;
    let sub_ph = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_ph").await, json!({
        "references": [reference(&v("bolt"), 4, Value::Null), reference(&v("nut"), 4, Value::Null)]
    })).await;
    let sub_ref = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_ref").await, json!({
        "references": [reference(&v("fixture"), 1, Value::Null), reference(&v("bolt"), 1, Value::Null)]
    })).await;
    let sub_pu = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_pu").await, json!({
        "references": [reference(&v("gear"), 2, Value::Null), reference(&v("bolt"), 6, Value::Null)]
    })).await;
    let sub_deep = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_deep").await, json!({
        "references": [
            reference(&v("tube"), 1, Value::Null),
            reference(&v("bearing"), 1, json!({ "purchased": 1 })),
        ]
    })).await;
    let sub_in = checkin_ok(&c, &new_item(&c, &proj, "BOM types sub_in").await, json!({
        "references": [
            reference(&v("tube"), 3, Value::Null),
            reference(&v("bearing"), 2, json!({ "purchased": 2 })),
            reference(&sub_deep, 1, Value::Null),
        ]
    })).await;

    // The top version. Its far.sc is a name that the PDM does not hold.
    let top_item = new_item(&c, &proj, "BOM types top").await;
    let top_refs = |sub_in: &str| json!([
        reference(&v("bolt"), 5, json!({ "reference": 1, "purchased": 1 })),
        reference(&v("cover"), 1, Value::Null),
        reference(&label, 1, json!({ "phantom": 1 })),
        reference(&sub_n, 2, Value::Null),
        reference(&sub_ph, 3, json!({ "phantom": 3 })),
        reference(&sub_ref, 1, json!({ "reference": 1 })),
        reference(&sub_pu, 1, json!({ "purchased": 1 })),
        reference(sub_in, 2, json!({ "inseparable": 2 })),
    ]);
    let far = json!([{ "name": "far.sc", "occurrences": 3, "bom_types": { "reference": 1 } }]);
    let top = checkin_ok(&c, &top_item, json!({
        "references": top_refs(&sub_in),
        "unresolved_references": far.clone(),
    })).await;

    // 1. The first level of the top version.
    let answer = get_json(&c, &format!("/versions/{top}/bom")).await;
    let lines = &answer["lines"];
    assert_eq!(line_of(lines, &v("bolt"), "normal")["occurrences"], 15, "bolt normal: {answer}");
    assert_eq!(line_of(lines, &v("bolt"), "purchased")["occurrences"], 1);
    assert_eq!(line_of(lines, &v("nut"), "normal")["occurrences"], 12);
    assert_eq!(line_of(lines, &sub_n, "normal")["occurrences"], 2);
    assert_eq!(line_of(lines, &sub_pu, "purchased")["occurrences"], 1);
    assert_eq!(line_of(lines, &sub_in, "inseparable")["occurrences"], 2);
    assert_eq!(line_of(lines, &v("cover"), "normal")["occurrences"], 1);
    assert_eq!(line_of(lines, &label, "phantom")["occurrences"], 1);
    let not_counted = answer["not_counted"].as_array().expect("not_counted");
    assert_eq!(not_counted.len(), 4, "bolt reference, sub_ref, sub_ph and far.sc: {answer}");
    assert_eq!(answer["counts"]["not_counted"], 4);
    assert_eq!(answer["total"], 9, "nine counted rows: {answer}");
    let far_line = lines
        .as_array()
        .expect("lines")
        .iter()
        .find(|l| l["name"] == "far.sc")
        .expect("far.sc line");
    assert_eq!(far_line["occurrences"], 2);
    assert_eq!(far_line["bom_type"], "normal");

    // 2. The release writes the same lines, and its answer counts the counted rows.
    let released = release_item(&c, &top_item).await;
    assert_eq!(released["bom"]["lines"], 9, "the release counts nine rows: {released}");
    let rev = released["revision"]["id"].as_str().expect("revision id").to_string();
    let level = get_json(&c, &format!("/releases/{rev}/bom")).await;
    assert_eq!(level["total"], 9);
    assert_eq!(level["not_counted"].as_array().map(Vec::len), Some(4));

    // A client that sends no types: the uses of sub_n are all normal.
    let sub_n_refs = get_json(&c, &format!("/versions/{sub_n}/references")).await;
    let bolt_ref = sub_n_refs["references"]
        .as_array()
        .expect("references")
        .iter()
        .find(|r| r["version_id"] == v("bolt").as_str())
        .expect("the bolt of sub_n");
    assert_eq!(bolt_ref["bom_types"], json!({ "normal": 2 }), "{sub_n_refs}");
    assert_eq!(bolt_ref["occurrences"], 2);

    // 3. The flat list.
    let flat = get_json(&c, &format!("/releases/{rev}/bom?view=flat")).await;
    assert_eq!(flat["total"], 11, "eleven flat rows: {flat}");
    assert_eq!(line_of(&flat["lines"], &v("bolt"), "normal")["quantity"], 19);
    assert_eq!(line_of(&flat["lines"], &v("plate"), "normal")["quantity"], 2);
    assert_eq!(line_of(&flat["lines"], &v("bearing"), "purchased")["quantity"], 6);
    assert_eq!(line_of(&flat["lines"], &v("nut"), "normal")["quantity"], 12);
    assert_eq!(line_of(&flat["lines"], &label, "phantom")["quantity"], 1);

    // The level below a version is the BOM of that version, also for an inseparable part and a phantom.
    let welded = get_json(&c, &format!("/releases/{rev}/bom?parent={sub_in}")).await;
    assert_eq!(welded["total"], 3, "tube, bearing and sub_deep: {welded}");
    assert_eq!(line_of(&welded["lines"], &v("tube"), "normal")["occurrences"], 3);
    assert_eq!(line_of(&welded["lines"], &v("bearing"), "purchased")["occurrences"], 2);
    let set = get_json(&c, &format!("/releases/{rev}/bom?parent={sub_ph}")).await;
    assert_eq!(set["total"], 2, "bolt and nut: {set}");
    assert_eq!(line_of(&set["lines"], &v("nut"), "normal")["occurrences"], 4);

    // 4. The CSV.
    let body = get_csv(&c, &format!("/releases/{rev}/bom?format=csv")).await;
    let rows: Vec<&str> = body.lines().collect();
    assert_eq!(rows.len(), 10, "a header and nine counted rows: {body}");
    assert!(rows[0].ends_with(",bom_type"), "bom_type is the last column: {}", rows[0]);
    assert!(rows[1..].iter().all(|r| !r.contains("reference")), "no reference row: {body}");

    // 6. The child releases at the release stay as they were.
    let bolt_release = release_item(&c, &plain["bolt"].0).await;
    let bolt_rev = bolt_release["revision"]["id"].as_str().expect("bolt revision").to_string();
    assert!(!bolt_rev.is_empty());
    let frozen = get_json(&c, &format!("/releases/{rev}/bom")).await;
    let bolt_line = line_of(&frozen["lines"], &v("bolt"), "normal");
    assert!(bolt_line["release_kind"].is_null(), "the release kept no child release: {bolt_line}");
    // The nut is reached only through the phantom sub_ph. Its line stays frozen as well.
    let nut_line = line_of(&frozen["lines"], &v("nut"), "normal");
    assert!(nut_line["release_kind"].is_null(), "the nut had no release at the release: {nut_line}");
    let now = get_json(&c, &format!("/versions/{top}/bom")).await;
    assert_eq!(line_of(&now["lines"], &v("bolt"), "normal")["release_kind"], "production");

    // 8. The feed counts the counted rows. The purchased setting leaves its two purchased lines out.
    let entry = get_json(&c, &format!("/releases/{rev}")).await;
    assert_eq!(entry["bom"]["parts"], 8, "eight resolved rows: {entry}");
    assert_eq!(entry["bom"]["unresolved"], 1);
    assert_eq!(entry["bom"]["unreleased"], 8);
    set_settings(&c, "warn", true).await;
    let entry = get_json(&c, &format!("/releases/{rev}")).await;
    assert_eq!(entry["bom"]["unreleased"], 6, "two purchased rows need no release: {entry}");
    set_settings(&c, "warn", false).await;

    // 5. Bad types are refused, the version is not made, and the message names the version.
    let bad_item = new_item(&c, &proj, "BOM types bad").await;
    let first = checkin_ok(&c, &bad_item, json!({})).await;
    let bad_cases = [
        json!({ "references": [reference(&v("bolt"), 1, json!({ "bogus": 1 }))] }),
        json!({ "references": [reference(&v("bolt"), 1, json!({ "phantom": -1 }))] }),
        json!({ "references": [reference(&v("bolt"), 2, json!({ "phantom": 2, "purchased": 1 }))] }),
        json!({ "references": [reference(&v("bolt"), 3, json!({ "normal": 1, "phantom": 1 }))] }),
        json!({ "references": [{ "version_id": v("bolt"), "occurrences": 1, "kind": "drawing", "bom_types": { "purchased": 1 } }] }),
        json!({ "unresolved_references": [{ "name": "x.sc", "occurrences": 1, "bom_types": { "phantom": 2 } }] }),
    ];
    for case in bad_cases {
        let (s, answer) = checkin_extra(&c, &bad_item, case).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a bad BOM type is refused: {answer}");
        let message = common::error_message(&answer);
        assert!(
            message.contains("reference to version") || message.contains("unresolved reference"),
            "the refusal names the version or the name: {answer}"
        );
    }
    let head = get_json(&c, &format!("/items/{bad_item}")).await;
    assert_eq!(head["head_version"]["id"], first, "no version was made by the refused check-ins");

    // 7. Compare reports a change of the split of one child. Version 2 of the top takes two of the
    // five bolts as purchased. The quantity of the bolts is still 16, so only `bom_type` changes.
    let mut refs_v2 = top_refs(&sub_in);
    refs_v2[0] = reference(&v("bolt"), 5, json!({ "reference": 1, "purchased": 2 }));
    checkin_ok(&c, &top_item, json!({
        "references": refs_v2,
        "unresolved_references": far,
    })).await;
    let second = release_item(&c, &top_item).await;
    let rev2 = second["revision"]["id"].as_str().expect("revision id").to_string();
    let compare = get_json(
        &c,
        &format!("/items/{top_item}/revisions/compare?a={rev}&b={rev2}"),
    )
    .await;
    let bolt_entry = compare["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|e| e["child_item_id"] == plain["bolt"].0.as_str())
        .expect("a bolt entry");
    assert_eq!(bolt_entry["status"], "changed", "{compare}");
    // The bolt got a production release after the first release, so `release` changes too.
    assert_eq!(bolt_entry["changes"], json!(["release", "bom_type"]), "{bolt_entry}");
    assert_eq!(bolt_entry["a"]["bom_types"]["purchased"], 1);
    assert_eq!(bolt_entry["b"]["bom_types"]["purchased"], 2);

    // 10. The capability and the settings defaults.
    let caps = get_json(&c, "/capabilities").await;
    assert!(caps.to_string().contains("bom_types"), "the capability is listed: {caps}");
    let settings = get_json(&c, "/settings/release-bom").await;
    assert_eq!(settings["release_bom_skip_purchased"], false);
    let (s, _) = send(&c, Method::PUT, "/settings/release-bom", &admin, Some(json!({}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a PUT with no setting is refused");

    // The strict checks run after the settings above.
    strict_purchased_and_reference(&c).await;
}

/// `strict` refuses a purchased part with no release, the setting lets it through, and a reference
/// never refuses.
async fn strict_purchased_and_reference(c: &Client) {
    let proj = project(c, &admin_token()).await;
    // A purchased part and a reference part, neither released.
    let bought = new_item(&c, &proj, "BOM types bought").await;
    let bought_v = checkin_ok(&c, &bought, json!({})).await;
    let other = new_item(&c, &proj, "BOM types other").await;
    let other_v = checkin_ok(&c, &other, json!({})).await;
    let purchased_user = new_item(&c, &proj, "BOM types purchased user").await;
    checkin_ok(&c, &purchased_user, json!({
        "references": [reference(&bought_v, 1, json!({ "purchased": 1 }))]
    })).await;
    let reference_user = new_item(&c, &proj, "BOM types reference user").await;
    checkin_ok(&c, &reference_user, json!({
        "references": [reference(&other_v, 1, json!({ "reference": 1 }))]
    })).await;

    set_settings(c, "strict", false).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{purchased_user}/release"),
        &admin_token(),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "a purchased part with no release refuses: {v}");
    assert!(
        common::error_message(&v).contains("(no release)"),
        "the refusal names the part with no release: {v}"
    );

    set_settings(c, "strict", true).await;
    let released = release_item(c, &purchased_user).await;
    assert!(released["revision"]["id"].is_string(), "with the setting on it releases: {released}");

    release_item(c, &reference_user).await;
    set_settings(c, "warn", false).await;
}

/// A GET of a CSV answer, as text.
async fn get_csv(c: &Client, path: &str) -> String {
    let r = c
        .get(format!("{}{path}", common::base()))
        .bearer_auth(admin_token())
        .send()
        .await
        .expect("the CSV request");
    assert_eq!(r.status(), StatusCode::OK, "GET {path}");
    r.text().await.unwrap_or_default()
}
