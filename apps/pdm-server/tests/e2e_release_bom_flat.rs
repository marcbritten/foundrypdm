//! End-to-end check of the lower levels, the flat list and the CSV of a release BOM (PR 6): the
//! `view`, `parent` and `format` query parameters of `GET /releases/{id}/bom`.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval off, sets the BOM check to warn, and creates a project, items, versions and releases.
//!
//! Checks:
//!   1. TOP uses SUB 3 times and BOLT once. SUB uses BOLT 2 times and PLATE once. The flat list of
//!      the TOP release has SUB 3 (level 1), BOLT 7 (level 1) and PLATE 3 (level 2). BOLT shows the
//!      release it had before the TOP release. PLATE shows none, because it was released later.
//!   2. TOP uses SUB v1, and SUB uses PART v1. TOP also uses PART v2 directly. The flat list has two
//!      PART entries, one for each version.
//!   3. A drawing under SUB is not in the flat list of its tree.
//!   4. `parent=<SUB version>` gives SUB's two lines. The BOLT line shows its release from before the
//!      TOP release. The PLATE line shows no release, because its release came after the TOP release.
//!   5. `format=csv` gives the header row and one row for each line. The file names follow the rule.
//!      A description `=1+1` comes out as `'=1+1`. A description `a,"b"` comes out as `"a,""b"""`.
//!   6. A chain of 34 versions gives 400 `bom_too_deep` for the flat list. A chain of 4 levels with
//!      `occurrences` 1000000 at each level gives 400 `bom_overflow`.
//!   7. `view=wide`, `format=xml` and `view=flat` with `parent` give 400. A `parent` that is not an id
//!      gives 400 from the query parser. A `parent` that is not a version gives 404.
//!   8. `GET /capabilities` lists `release_bom_flat`.

mod common;

use common::{admin_token, base, client, enabled, raw, send, upload};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("release-bom-flat-{key}") })),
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

/// Sets the BOM check of the organization. A strict check would refuse the releases below.
async fn set_check(c: &Client, mode: &str) {
    let (s, v) = send(
        c,
        Method::PUT,
        "/settings/release-bom",
        &admin_token(),
        Some(json!({ "release_bom_check": mode })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set the BOM check to {mode}: {v}");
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
/// A second version names the head as its base. Returns the version id.
async fn checkin_with(c: &Client, item: &str, references: Value, unresolved: Value) -> String {
    let admin = admin_token();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-bom-flat" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    let (s, blob) = upload(c, &admin, format!("release bom flat {item}").into_bytes()).await;
    assert!(s.is_success(), "upload for {item}: {s} {blob}");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("bom-flat-{item}.solvecraft"),
        "workstation": "e2e-bom-flat",
    });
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

/// Releases the head of `item` as production. Returns the revision id.
async fn release_rev(c: &Client, item: &str) -> String {
    let answer = release_item(c, &admin_token(), item, json!({})).await;
    answer["revision"]["id"]
        .as_str()
        .expect("revision id")
        .to_string()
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

/// A GET that keeps the status, the headers and the text of the answer.
async fn get_raw(c: &Client, path: &str) -> (StatusCode, reqwest::header::HeaderMap, String) {
    let r = c
        .get(format!("{}{path}", base()))
        .bearer_auth(admin_token())
        .send()
        .await
        .expect("request");
    let status = r.status();
    let headers = r.headers().clone();
    (status, headers, r.text().await.unwrap_or_default())
}

/// The file name part of a CSV of a release BOM. Each character that is not an ASCII letter, a
/// digit, `.`, `_` or `-` becomes `_`.
fn file_part(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn header_text(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
#[ignore]
async fn e2e_release_bom_flat_levels_and_csv() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, false).await;
    set_check(&c, "warn").await;
    let proj = project(&c, &admin, &key).await;

    // Tree one. BOLT is released before the top. PLATE is released after it.
    let bolt = new_item(&c, &admin, &proj, "a,\"b\"").await;
    let ver_bolt = checkin_with(&c, &bolt, Value::Null, Value::Null).await;
    let answer_bolt = release_item(&c, &admin, &bolt, json!({})).await;
    let label_bolt = answer_bolt["revision"]["label"]
        .as_str()
        .expect("label of BOLT")
        .to_string();
    let plate = new_item(&c, &admin, &proj, "BOM flat plate").await;
    let ver_plate = checkin_with(&c, &plate, Value::Null, Value::Null).await;
    let sub = new_item(&c, &admin, &proj, "=1+1").await;
    let ver_sub = checkin_with(
        &c,
        &sub,
        json!([
            { "version_id": ver_bolt, "occurrences": 2, "kind": "model" },
            { "version_id": ver_plate, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let top = new_item(&c, &admin, &proj, "BOM flat top").await;
    checkin_with(
        &c,
        &top,
        json!([
            { "version_id": ver_sub, "occurrences": 3, "kind": "model" },
            { "version_id": ver_bolt, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let top_rev = release_rev(&c, &top).await;
    release_rev(&c, &plate).await;

    // 1. The flat list of the top release.
    let (s, flat) = send(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?view=flat&limit=500"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{flat}");
    assert_eq!(flat["total"], 3, "{flat}");
    let sub_line = line_for(&flat["lines"], &ver_sub);
    assert_eq!(sub_line["quantity"], 3, "{flat}");
    assert_eq!(sub_line["level"], 1, "{flat}");
    let bolt_line = line_for(&flat["lines"], &ver_bolt);
    assert_eq!(bolt_line["quantity"], 7, "{flat}");
    assert_eq!(bolt_line["level"], 1, "{flat}");
    assert_eq!(bolt_line["release_label"], label_bolt.as_str(), "{flat}");
    let plate_line = line_for(&flat["lines"], &ver_plate);
    assert_eq!(plate_line["quantity"], 3, "{flat}");
    assert_eq!(plate_line["level"], 2, "{flat}");
    assert!(plate_line["release_label"].is_null(), "{flat}");

    // 4. The lines below SUB, as the top release saw them.
    let (s, below) = send(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?parent={ver_sub}&limit=500"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{below}");
    assert_eq!(below["parent"], ver_sub.as_str(), "{below}");
    assert_eq!(below["total"], 2, "{below}");
    let bolt_below = line_for(&below["lines"], &ver_bolt);
    assert_eq!(bolt_below["release_label"], label_bolt.as_str(), "{below}");
    let plate_below = line_for(&below["lines"], &ver_plate);
    assert!(
        plate_below["release_label"].is_null(),
        "a release after the top release does not show: {below}"
    );

    // 5. The CSV of the flat list. The file name has `-flat-bom.csv`.
    let part_number = flat["release"]["part_number"]
        .as_str()
        .expect("part number of the release")
        .to_string();
    let label = flat["release"]["label"].as_str().unwrap_or("").to_string();
    let (s, headers, body) =
        get_raw(&c, &format!("/releases/{top_rev}/bom?view=flat&format=csv")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        header_text(&headers, "content-type"),
        "text/csv; charset=utf-8"
    );
    let expected_name = file_part(&format!("{part_number}-{label}-flat-bom.csv"));
    assert_eq!(
        header_text(&headers, "content-disposition"),
        format!("attachment; filename=\"{expected_name}\"")
    );
    let rows: Vec<&str> = body.split("\r\n").filter(|r| !r.is_empty()).collect();
    assert_eq!(rows.len(), 4, "a header and three lines: {body}");
    assert_eq!(
        rows[0],
        "level,parent_part_number,part_number,description,release_label,release_kind,version,kind,quantity,item_id,version_id,name,bom_type"
    );
    assert!(body.contains(",'=1+1,"), "a formula is guarded: {body}");
    assert!(
        body.contains("\"a,\"\"b\"\"\""),
        "a quoted cell is doubled: {body}"
    );

    // 5. The CSV of the level view. The file name has `-bom.csv`, and each row has the release as parent.
    let (s, headers, body) = get_raw(&c, &format!("/releases/{top_rev}/bom?format=csv")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let expected_name = file_part(&format!("{part_number}-{label}-bom.csv"));
    assert_eq!(
        header_text(&headers, "content-disposition"),
        format!("attachment; filename=\"{expected_name}\"")
    );
    let rows: Vec<&str> = body.split("\r\n").filter(|r| !r.is_empty()).collect();
    assert_eq!(rows.len(), 3, "a header and the two direct lines: {body}");
    for row in &rows[1..] {
        assert!(
            row.starts_with(format!("1,{part_number},").as_str()),
            "a level 1 row with the release as parent: {row}"
        );
    }

    // Tree two. PART is used at two versions: v1 under SUB, v2 directly under TOP.
    let part = new_item(&c, &admin, &proj, "BOM flat part").await;
    let part_v1 = checkin_with(&c, &part, Value::Null, Value::Null).await;
    let part_v2 = checkin_with(&c, &part, Value::Null, Value::Null).await;
    let sub2 = new_item(&c, &admin, &proj, "BOM flat sub two").await;
    let sub2_ver = checkin_with(
        &c,
        &sub2,
        json!([{ "version_id": part_v1, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let top2 = new_item(&c, &admin, &proj, "BOM flat top two").await;
    checkin_with(
        &c,
        &top2,
        json!([
            { "version_id": sub2_ver, "occurrences": 1, "kind": "model" },
            { "version_id": part_v2, "occurrences": 1, "kind": "model" },
        ]),
        Value::Null,
    )
    .await;
    let top2_rev = release_rev(&c, &top2).await;

    // 2. Two PART entries, one for each version.
    let (s, flat2) = send(
        &c,
        Method::GET,
        &format!("/releases/{top2_rev}/bom?view=flat&limit=500"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{flat2}");
    assert_eq!(flat2["total"], 3, "{flat2}");
    let part_entries: Vec<&Value> = flat2["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .filter(|l| l["child_item_id"] == part.as_str())
        .collect();
    assert_eq!(part_entries.len(), 2, "{flat2}");
    assert_eq!(
        line_for(&flat2["lines"], &part_v1)["quantity"],
        1,
        "{flat2}"
    );
    assert_eq!(
        line_for(&flat2["lines"], &part_v2)["quantity"],
        1,
        "{flat2}"
    );

    // Tree three. A drawing under SUB is not walked and is not in the flat list.
    let drawing = new_item(&c, &admin, &proj, "BOM flat drawing").await;
    let ver_drawing = checkin_with(&c, &drawing, Value::Null, Value::Null).await;
    let sub3 = new_item(&c, &admin, &proj, "BOM flat sub with a drawing").await;
    let sub3_ver = checkin_with(
        &c,
        &sub3,
        json!([{ "version_id": ver_drawing, "occurrences": 1, "kind": "drawing" }]),
        Value::Null,
    )
    .await;
    let top3 = new_item(&c, &admin, &proj, "BOM flat top with a drawing").await;
    checkin_with(
        &c,
        &top3,
        json!([{ "version_id": sub3_ver, "occurrences": 1, "kind": "model" }]),
        Value::Null,
    )
    .await;
    let top3_rev = release_rev(&c, &top3).await;
    let (s, flat3) = send(
        &c,
        Method::GET,
        &format!("/releases/{top3_rev}/bom?view=flat&limit=500"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{flat3}");
    assert_eq!(flat3["total"], 1, "only SUB is in the flat list: {flat3}");
    assert_eq!(line_for(&flat3["lines"], &sub3_ver)["level"], 1, "{flat3}");
    let drawing_in_list = flat3["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .any(|l| l["child_version_id"] == ver_drawing.as_str());
    assert!(
        !drawing_in_list,
        "a drawing is not in the flat list: {flat3}"
    );

    // 6. A chain of 34 versions, each using the next once. The walk is too deep.
    let mut below_chain: Option<String> = None;
    let mut chain_top = String::new();
    for n in (0..34).rev() {
        let item = new_item(&c, &admin, &proj, &format!("BOM chain {n}")).await;
        let refs = match &below_chain {
            Some(v) => json!([{ "version_id": v, "occurrences": 1, "kind": "model" }]),
            None => Value::Null,
        };
        let ver = checkin_with(&c, &item, refs, Value::Null).await;
        if n == 0 {
            chain_top = item;
        }
        below_chain = Some(ver);
    }
    let chain_rev = release_rev(&c, &chain_top).await;
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{chain_rev}/bom?view=flat"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["reason"], "bom_too_deep", "{v}");

    // 6. Four levels with 1000000 uses at each level. The quantity of the fourth overflows.
    let mut below_big: Option<String> = None;
    let mut big_top = String::new();
    for n in (0..5).rev() {
        let item = new_item(&c, &admin, &proj, &format!("BOM overflow {n}")).await;
        let refs = match &below_big {
            Some(v) => json!([{ "version_id": v, "occurrences": 1000000, "kind": "model" }]),
            None => Value::Null,
        };
        let ver = checkin_with(&c, &item, refs, Value::Null).await;
        if n == 0 {
            big_top = item;
        }
        below_big = Some(ver);
    }
    let big_rev = release_rev(&c, &big_top).await;
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{big_rev}/bom?view=flat"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["reason"], "bom_overflow", "{v}");

    // 7. Bad query values. The answers are 400 for a bad value and 404 for a version that is not
    // of the organization.
    let (s, v) = raw(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?view=wide"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "view=wide: {v}");
    let (s, v) = raw(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?format=xml"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "format=xml: {v}");
    let (s, v) = raw(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?parent=not-an-id"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "parent is not an id: {v}");
    let (s, v) = raw(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?parent={}", uuid::Uuid::new_v4()),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "parent is not a version: {v}");
    let (s, v) = raw(
        &c,
        Method::GET,
        &format!("/releases/{top_rev}/bom?view=flat&parent={ver_sub}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "parent with view=flat: {v}");

    // 8. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x == "release_bom_flat")),
        "{v}"
    );

    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/projects/{proj}"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "delete the project: {s} {v}");
}
