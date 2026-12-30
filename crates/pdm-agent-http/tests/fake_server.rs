//! The HTTP adapter against a fake server on loopback: addresses, redirects, refusals by reason,
//! timeouts, who acts, digests, that the token never shows in an error, and the device sign-in.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::BomType;
use pdm_agent_core::server::{CamEvent, CamFileRef, CamPieceRef, CamRecord, EditLine, Holder, ItemFields, Link, LinkKind, PathCheck, Server, ServerError, Unresolved, Uses};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_solidcraft::split::flow::{SplitCli, split_design};
use pdm_agent_solidcraft::links::SolidCraftLinks;
use pdm_agent_http::HttpServer;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ME: &str = "11111111-1111-1111-1111-111111111111";
const ITEM: &str = "22222222-2222-2222-2222-222222222222";
const V1: &str = "33333333-3333-3333-3333-333333333333";
const V2: &str = "44444444-4444-4444-4444-444444444444";
const TOKEN: &str = "SECRET-TOKEN-do-not-show";
const V3: &str = "55555555-aaaa-5555-aaaa-555555555555";
const FILE_ID: &str = "77777777-7777-7777-7777-777777777777";
const PART_A: &str = "88888888-0000-4000-8000-00000000000a";
const PART_A_V: &str = "88888888-aaaa-4000-8000-00000000000a";
const PART_B: &str = "88888888-0000-4000-8000-00000000000b";
const PART_B_V: &str = "88888888-aaaa-4000-8000-00000000000b";
const BLOB: &str = "88888888-8888-8888-8888-888888888888";

/// No route: axum's 404 with an empty body.
fn no_route() -> Answer {
    (404, Vec::new(), Vec::new())
}

/// Upstream's `VersionDetail` (pdm-core): no `item_id`, `author_email`, `workstation` or links.
/// Its own `version` field is the major version, a number.
fn detail(id: &str, seq: u64, bytes: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "id": id, "file_id": FILE_ID, "seq": seq, "version": 1, "revision": seq, "blob_id": BLOB,
        "author_id": ME, "committed_at": "2026-12-08T10:00:00Z", "commit_message": "",
        "base_version_id": null, "native_format": "sc", "sha256": sha(bytes), "size_bytes": bytes.len(),
        "thumbnail_sha256": null, "thumbnail_error": null, "derived_step_sha256": null,
        "derived_step_size_bytes": null, "derived_solidcraft_sha256": null,
        "derived_solidcraft_size_bytes": null, "derived_solidcraft_error": null,
        "derived_solidcraft_job_id": null, "mime_type": "application/octet-stream",
        "filename": "part.sc", "author_name": "Me Myself"
    })
}

/// Upstream's `GET /items/{id}` (routes.rs `get_item`), with `path` (PR 4) and `lease` (PR 5).
/// Versions newest first. `GET /items/by-path` gives the same answer.
fn upstream_item(path: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "item": { "id": ITEM, "owner_id": ME, "name": "part.sc" },
        "file": { "id": FILE_ID, "item_id": ITEM, "filename": "part.sc", "mime_type": "application/octet-stream", "created_at": "2026-12-08T09:00:00Z" },
        "lock": null,
        "versions": [detail(V2, 2, b"two"), detail(V1, 1, b"one")],
        "head_version": detail(V2, 2, b"two"),
        "path": path,
        "lease": null
    })
}

/// An upstream server (no fork version routes) at `path`, whose `GET /items/paths` answers `paths`.
fn upstream_fake_with(path: Option<&str>, paths: serde_json::Value) -> Fake {
    let item = upstream_item(path);
    let versions = serde_json::json!({ "versions": [detail(V2, 2, b"two"), detail(V1, 1, b"one")] });
    serve(Arc::new(move |method, p, _| match (method, p) {
        (_, "/me") => me(),
        ("GET", p) if p == format!("/items/{ITEM}") => json(200, item.clone()),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/part.sc") => json(200, item.clone()),
        ("GET", p) if p == format!("/items/{ITEM}/versions") => json(200, versions.clone()),
        ("GET", p) if p.starts_with("/items/paths") => json(200, paths.clone()),
        ("GET", p) if p == format!("/versions/{V1}/blob") => (200, vec![("content-digest".into(), format!("sha-256={}", sha(b"one")))], b"one".to_vec()),
        ("GET", p) if p == format!("/versions/{V2}/blob") => (200, vec![("content-digest".into(), format!("sha-256={}", sha(b"two")))], b"two".to_vec()),
        ("POST", p) if p == format!("/items/{ITEM}/checkout") => json(200, serde_json::json!({ "lock": { "acquired_at": "2026-12-08T10:00:00Z" } })),
        ("DELETE", p) if p.starts_with(&format!("/items/{ITEM}/checkout")) => json(200, serde_json::json!({})),
        ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(b"new") } })),
        ("POST", p) if p == format!("/items/{ITEM}/checkin") => json(
            200,
            serde_json::json!({ "version": {
                "id": V3, "file_id": FILE_ID, "seq": 3, "version": 1, "revision": 3, "blob_id": BLOB,
                "author_id": ME, "committed_at": "2026-12-08T11:00:00Z", "commit_message": "", "base_version_id": V2,
                "native_format": "sc", "measurements": null, "thumbnail_sha256": null, "thumbnail_size_bytes": null,
                "thumbnail_error": null
            } }),
        ),
        _ => no_route(),
    }))
}

/// The upstream server with `part.sc` at its path and two versions.
fn upstream_fake() -> Fake {
    upstream_fake_with(Some("Job/part.sc"), serde_json::json!({
        "items": [ { "item_id": ITEM, "path": "Job/part.sc", "head": detail(V2, 2, b"two"), "lock": null } ],
        "total": 1
    }))
}

/// An upstream server whose `GET /capabilities` lists `features` (`None`: no such route). Item
/// `ITEM` has V1 (`reference_items` 0) and V2 (`reference_items` 2). V2 uses PART_A_V, then
/// PART_B_V, one row on each page of `GET /versions/{V2}/references`. `GET /versions/{id}` knows V1
/// and V2. The second value keeps each check-in body.
fn reference_fake(features: Option<&'static [&'static str]>) -> (Fake, Arc<Mutex<Vec<serde_json::Value>>>) {
    reference_fake_with(features, None, "model")
}

/// As [`reference_fake`], with a check-in answer of `refusal` (status and body) when given, and
/// PART_B's reference rows of kind `part_b_kind`.
fn reference_fake_with(
    features: Option<&'static [&'static str]>,
    refusal: Option<(u16, serde_json::Value)>,
    part_b_kind: &'static str,
) -> (Fake, Arc<Mutex<Vec<serde_json::Value>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    let v1 = { let mut d = detail(V1, 1, b"one"); d["reference_items"] = serde_json::json!(0); d };
    let v2 = { let mut d = detail(V2, 2, b"two"); d["reference_items"] = serde_json::json!(2); d };
    let mut item = upstream_item(Some("Job/part.sc"));
    item["versions"] = serde_json::json!([v2.clone(), v1.clone()]);
    item["head_version"] = v2.clone();
    let versions = serde_json::json!({ "versions": [v2.clone(), v1.clone()] });
    let paths = serde_json::json!({ "items": [ { "item_id": ITEM, "path": "Job/part.sc", "head": v2.clone(), "lock": null } ], "total": 1 });
    let row = |item: &str, version: &str, kind: &str| serde_json::json!({ "item_id": item, "item_number": "P", "version_id": version, "version": 1, "kind": kind, "occurrences": 1 });
    let fake = serve(Arc::new(move |method, p, body| match (method, p) {
        (_, "/me") => me(),
        ("GET", "/capabilities") => match features {
            Some(f) => json(200, serde_json::json!({ "api": 1, "version": "0.1.0", "features": f })),
            None => no_route(),
        },
        ("GET", p) if p == format!("/items/{ITEM}") => json(200, item.clone()),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/part.sc") => json(200, item.clone()),
        ("GET", p) if p == format!("/items/{ITEM}/versions") => json(200, versions.clone()),
        ("GET", p) if p.starts_with("/items/paths") => json(200, paths.clone()),
        ("GET", p) if p == format!("/versions/{V2}/references?offset=0&limit=1000") => json(200, serde_json::json!({ "references": [row(PART_A, PART_A_V, "model")], "total": 2 })),
        ("GET", p) if p == format!("/versions/{V2}/references?offset=1&limit=1000") => json(200, serde_json::json!({ "references": [row(PART_B, PART_B_V, part_b_kind)], "total": 2 })),
        ("POST", "/items/by-path") => json(200, serde_json::json!({ "item": { "id": ITEM } })),
        ("POST", p) if p == format!("/items/{ITEM}/checkout") => json(200, serde_json::json!({ "lock": { "acquired_at": "2026-12-08T10:00:00Z" } })),
        ("GET", p) if p == format!("/versions/{V1}") => json(200, serde_json::json!({ "version": v1.clone() })),
        ("GET", p) if p == format!("/versions/{V2}") => json(200, serde_json::json!({ "version": v2.clone() })),
        ("GET", p) if p.starts_with("/versions/") && !p.contains("/blob") && !p.contains("/references") => json(404, serde_json::json!({ "error": { "code": "not_found", "message": "not found: version" } })),
        ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(b"new") } })),
        ("POST", p) if p == format!("/items/{ITEM}/checkin") => {
            kept.lock().unwrap().push(serde_json::from_slice(body).unwrap());
            match &refusal {
                Some((status, answer)) => json(*status, answer.clone()),
                None => json(200, serde_json::json!({ "version": { "id": V3, "file_id": FILE_ID, "seq": 3, "committed_at": "2026-12-08T11:00:00Z" } })),
            }
        }
        _ => no_route(),
    }));
    (fake, bodies)
}

/// A link to `version` of `item`.
fn link(item: &str, version: &str) -> Link {
    Link { item: item.into(), version: version.into(), kind: LinkKind::Model, bom_type: BomType::Normal }
}

#[test]
fn with_version_references_a_check_in_sends_references_and_reads_links_back() {
    let (fake, bodies) = reference_fake(Some(&["item_paths", "version_references"]));
    let server = connect(&fake);
    assert_eq!(server.features(), ["item_paths".to_string(), "version_references".to_string()]);
    assert!(server.keeps_links());

    let holder = server.holder("PC-A");
    let sent = [link(PART_A, PART_A_V), link(PART_A, PART_A_V), link(PART_B, PART_B_V)];
    let v = server.check_in(ITEM, V2, b"new", &holder, &sent, false).unwrap();
    assert_eq!(v.links, vec![link(PART_A, PART_A_V), link(PART_B, PART_B_V)]);
    let body = bodies.lock().unwrap()[0].clone();
    assert_eq!(
        body["references"],
        serde_json::json!([{ "version_id": PART_A_V, "occurrences": 2, "kind": "model" }, { "version_id": PART_B_V, "occurrences": 1, "kind": "model" }])
    );
    assert!(body.get("links").is_none(), "{body}");

    // Both pages of the references are read.
    let both = vec![link(PART_A, PART_A_V), link(PART_B, PART_B_V)];
    assert_eq!(server.item(ITEM).unwrap().current.links, both);
    assert_eq!(server.find(&ProjectPath::new("Job/part.sc").unwrap()).unwrap().unwrap().current.links, both);
    assert_eq!(server.items().unwrap()[0].current.links, both);
    let versions = server.versions(ITEM).unwrap();
    assert!(versions[0].links.is_empty(), "V1 uses nothing");
    assert_eq!(versions[1].links, both);
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.contains(&format!("GET /versions/{V2}/references?offset=1&limit=1000")), "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with(&format!("GET /versions/{V1}/references"))), "reference_items 0 needs no read: {seen:?}");
    // The check-in's base comes from the item's own list.
    assert_eq!(count(&seen, &format!("GET /versions/{V2}")), 0, "{seen:?}");
}

#[test]
fn a_noted_check_in_sends_a_commit_message() {
    let (fake, bodies) = reference_fake(Some(&["item_paths", "version_references"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let note = "fusion_version: 7, from the sidecar file part.sc.x.json";
    server.check_in_noted(ITEM, V2, b"new", &holder, &[], false, note).unwrap();
    let kept = bodies.lock().unwrap()[0].clone();
    assert_eq!(kept["commit_message"], note, "{kept}");
    server.check_in(ITEM, V2, b"new", &holder, &[], false).unwrap();
    let plain = bodies.lock().unwrap()[1].clone();
    assert!(plain.get("commit_message").is_none(), "{plain}");
}

/// The bytes of a new item added with one link, on a `reference_fake` with `features`: the
/// add's check-in body.
fn added_part_body(features: Option<&'static [&'static str]>) -> serde_json::Value {
    let (fake, bodies) = reference_fake(features);
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let item = server.add(&ProjectPath::new("Job/new.sc").unwrap(), b"new", &holder, &[link(PART_A, PART_A_V)]).unwrap();
    assert_eq!(item.id, ITEM);
    bodies.lock().unwrap()[0].clone()
}

#[test]
fn an_added_item_sends_its_links_as_references() {
    let with = added_part_body(Some(&["version_references"]));
    assert_eq!(with["references"], serde_json::json!([{ "version_id": PART_A_V, "occurrences": 1, "kind": "model" }]), "{with}");
    let without = added_part_body(None);
    assert!(without.get("references").is_none(), "{without}");
}

/// Uses with a Drawing and a Model of PART_A, a Drawing of PART_B, and two unresolved names (`x`
/// twice): the kinds and counts the check-in must send. The drawing of PART_A adds nothing to its count.
fn mixed_uses() -> Uses {
    Uses {
        links: vec![
            Link { item: PART_A.into(), version: PART_A_V.into(), kind: LinkKind::Drawing, bom_type: BomType::Normal },
            Link { item: PART_B.into(), version: PART_B_V.into(), kind: LinkKind::Drawing, bom_type: BomType::Normal },
            Link { item: PART_A.into(), version: PART_A_V.into(), kind: LinkKind::Model, bom_type: BomType::Normal },
        ],
        unresolved: vec![
            Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Model, bom_type: BomType::Normal },
            Unresolved { name: "Drawing/y.dxf".into(), kind: LinkKind::Drawing, bom_type: BomType::Normal },
            Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Model, bom_type: BomType::Normal },
        ],
        reported: false,
        own_bodies: None,
    }
}

/// Uses with BOM types: PART_A is a phantom, a reference and a normal use, PART_B is drawn, and
/// the missing name `Drawing/x.dxf` is one purchased use. The design has bodies of its own.
fn typed_uses() -> Uses {
    Uses {
        links: vec![
            Link { item: PART_A.into(), version: PART_A_V.into(), kind: LinkKind::Model, bom_type: BomType::Phantom },
            Link { item: PART_A.into(), version: PART_A_V.into(), kind: LinkKind::Model, bom_type: BomType::Reference },
            Link { item: PART_A.into(), version: PART_A_V.into(), kind: LinkKind::Model, bom_type: BomType::Normal },
            Link { item: PART_B.into(), version: PART_B_V.into(), kind: LinkKind::Drawing, bom_type: BomType::Normal },
        ],
        unresolved: vec![Unresolved { name: "Drawing/x.dxf".into(), kind: LinkKind::Model, bom_type: BomType::Purchased }],
        reported: false,
        own_bodies: Some(true),
    }
}

#[test]
fn a_check_in_with_bom_types_sends_the_counts_and_own_bodies() {
    let features: &[&str] = &["version_references", "unresolved_references", "bom_types"];
    let (fake, bodies) = reference_fake(Some(features));
    let server = connect(&fake);
    assert!(server.keeps_bom_types());
    let holder = server.holder("PC-A");
    server.check_in_using(ITEM, V2, b"new", &holder, &typed_uses(), false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert_eq!(
        body["references"],
        serde_json::json!([
            { "version_id": PART_A_V, "occurrences": 3, "kind": "model", "bom_types": { "phantom": 1, "reference": 1 } },
            { "version_id": PART_B_V, "occurrences": 1, "kind": "drawing" }
        ]),
        "{body}"
    );
    assert_eq!(
        body["unresolved_references"],
        serde_json::json!([{ "name": "Drawing/x.dxf", "occurrences": 1, "kind": "model", "bom_types": { "purchased": 1 } }]),
        "{body}"
    );
    assert_eq!(body["own_bodies"], serde_json::json!(true), "{body}");
}

#[test]
fn a_check_in_without_bom_types_sends_no_types_and_no_own_bodies() {
    let (fake, bodies) = reference_fake(Some(&["version_references", "unresolved_references"]));
    let server = connect(&fake);
    assert!(!server.keeps_bom_types());
    let holder = server.holder("PC-A");
    server.check_in_using(ITEM, V2, b"new", &holder, &typed_uses(), false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert_eq!(
        body["references"],
        serde_json::json!([{ "version_id": PART_A_V, "occurrences": 3, "kind": "model" }, { "version_id": PART_B_V, "occurrences": 1, "kind": "drawing" }]),
        "{body}"
    );
    assert_eq!(body["unresolved_references"], serde_json::json!([{ "name": "Drawing/x.dxf", "occurrences": 1, "kind": "model" }]), "{body}");
    assert!(body.get("own_bodies").is_none(), "{body}");
}

#[test]
fn a_design_with_no_types_sends_the_same_body_with_or_without_the_capability() {
    let plain: &[&str] = &["version_references", "unresolved_references"];
    let with: &[&str] = &["version_references", "unresolved_references", "bom_types"];
    let mut sent = Vec::new();
    for features in [plain, with] {
        let (fake, bodies) = reference_fake(Some(features));
        let server = connect(&fake);
        let holder = server.holder("PC-A");
        server.check_in_using(ITEM, V2, b"new", &holder, &mixed_uses(), false, None).unwrap();
        sent.push(bodies.lock().unwrap()[0].clone());
    }
    assert_eq!(sent[0], sent[1], "a design with no types sends the same body");
    assert!(sent[1].get("own_bodies").is_none());
}

#[test]
fn a_check_in_sends_bom_types_only_with_version_references() {
    let (fake, _bodies) = reference_fake(Some(&["unresolved_references", "bom_types"]));
    let server = connect(&fake);
    assert!(!server.keeps_bom_types());
}

#[test]
fn a_check_in_sends_collapsed_references_and_unresolved_names_with_kinds() {
    let (fake, bodies) = reference_fake(Some(&["version_references", "unresolved_references"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    server.check_in_using(ITEM, V2, b"new", &holder, &mixed_uses(), false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert_eq!(
        body["references"],
        serde_json::json!([{ "version_id": PART_A_V, "occurrences": 1, "kind": "model" }, { "version_id": PART_B_V, "occurrences": 1, "kind": "drawing" }]),
        "{body}"
    );
    assert_eq!(
        body["unresolved_references"],
        serde_json::json!([{ "name": "Drawing/x.dxf", "occurrences": 2, "kind": "model" }, { "name": "Drawing/y.dxf", "occurrences": 1, "kind": "drawing" }]),
        "{body}"
    );
}

#[test]
fn unresolved_names_are_sent_only_with_their_feature() {
    let (fake, bodies) = reference_fake(Some(&["version_references"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    server.check_in_using(ITEM, V2, b"new", &holder, &mixed_uses(), false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert!(body.get("references").is_some(), "{body}");
    assert!(body.get("unresolved_references").is_none(), "{body}");

    let (fake, bodies) = reference_fake(None);
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    server.check_in_using(ITEM, V2, b"new", &holder, &mixed_uses(), false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert!(body.get("references").is_none(), "{body}");
    assert!(body.get("unresolved_references").is_none(), "{body}");
}

#[test]
fn a_design_with_no_links_sends_empty_lists_when_the_server_records_reports() {
    let (fake, bodies) = reference_fake(Some(&["version_references", "unresolved_references", "references_reported"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let uses = Uses { links: vec![], unresolved: vec![], reported: true, own_bodies: None };
    server.check_in_using(ITEM, V2, b"new", &holder, &uses, false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert_eq!(body["references"], serde_json::json!([]), "{body}");
    assert_eq!(body["unresolved_references"], serde_json::json!([]), "{body}");
}

#[test]
fn a_design_whose_links_did_not_read_sends_no_lists() {
    let (fake, bodies) = reference_fake(Some(&["version_references", "unresolved_references", "references_reported"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let uses = Uses { links: vec![], unresolved: vec![], reported: false, own_bodies: None };
    server.check_in_using(ITEM, V2, b"new", &holder, &uses, false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert!(body.get("references").is_none(), "{body}");
    assert!(body.get("unresolved_references").is_none(), "{body}");
}

#[test]
fn a_server_without_the_feature_gets_no_empty_lists() {
    let (fake, bodies) = reference_fake(Some(&["version_references", "unresolved_references"]));
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let uses = Uses { links: vec![], unresolved: vec![], reported: true, own_bodies: None };
    server.check_in_using(ITEM, V2, b"new", &holder, &uses, false, None).unwrap();
    let body = bodies.lock().unwrap()[0].clone();
    assert!(body.get("references").is_none(), "{body}");
    assert!(body.get("unresolved_references").is_none(), "{body}");
}

#[test]
fn a_422_on_a_check_in_with_references_is_refused_with_the_servers_message() {
    let refused = serde_json::json!({ "error": { "reason": "validation", "message": "version is not in this project" } });
    let (fake, _) = reference_fake_with(Some(&["version_references"]), Some((422, refused)), "model");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let e = server.check_in_using(ITEM, V2, b"new", &holder, &Uses::links(&[link(PART_A, PART_A_V)]), false, None).unwrap_err();
    assert_eq!(e, ServerError::ReferencesRefused("version is not in this project".into()));

    let silent = serde_json::json!({ "error": { "reason": "validation" } });
    let (fake, _) = reference_fake_with(Some(&["version_references"]), Some((422, silent)), "model");
    let server = connect(&fake);
    let e = server.check_in_using(ITEM, V2, b"new", &holder, &Uses::links(&[link(PART_A, PART_A_V)]), false, None).unwrap_err();
    assert_eq!(e, ServerError::ReferencesRefused("the PDM server answered 422".into()));
}

#[test]
fn a_422_on_a_check_in_with_empty_lists_is_not_a_refused_reference() {
    let refused = serde_json::json!({ "error": { "reason": "validation", "message": "the file name is not allowed" } });
    let (fake, _) = reference_fake_with(Some(&["version_references", "unresolved_references", "references_reported"]), Some((422, refused)), "model");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let uses = Uses { links: vec![], unresolved: vec![], reported: true, own_bodies: None };
    let e = server.check_in_using(ITEM, V2, b"new", &holder, &uses, false, None).unwrap_err();
    assert!(!matches!(e, ServerError::ReferencesRefused(_)), "{e:?}");
}

#[test]
fn a_read_reference_takes_its_kind_and_an_unknown_kind_is_a_model() {
    for (text, want) in [("drawing", LinkKind::Drawing), ("weird", LinkKind::Model)] {
        let (fake, _) = reference_fake_with(Some(&["version_references"]), None, text);
        let server = connect(&fake);
        let v2 = server.version_of(ITEM, V2).unwrap();
        assert_eq!(v2.links[1], Link { item: PART_B.into(), version: PART_B_V.into(), kind: want, bom_type: BomType::Normal }, "kind {text}");
    }
}

/// A fake whose property routes answer like upstream: `ITEM` has two properties, and any other
/// item is unknown. The second value keeps each property PUT body.
fn property_fake() -> (Fake, Arc<Mutex<Vec<serde_json::Value>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    let fake = serve(Arc::new(move |method, p, body| match (method, p) {
        (_, "/me") => me(),
        ("PUT", p) if p.starts_with(&format!("/items/{ITEM}/properties/")) => {
            kept.lock().unwrap().push(serde_json::from_slice(body).unwrap());
            json(200, serde_json::json!({ "property": {} }))
        }
        ("PUT", p) if p.contains("/properties/") => json(404, serde_json::json!({ "error": { "code": "not_found", "message": "not found: item" } })),
        ("GET", p) if p == format!("/items/{ITEM}/properties") => json(
            200,
            serde_json::json!({ "properties": [
                { "id": "p1", "item_id": ITEM, "prop_key": "split.count", "value_type": "number", "value": 2, "computed": false, "updated_at": "2026-12-08T10:00:00Z" },
                { "id": "p2", "item_id": ITEM, "prop_key": "split body", "value_type": "text", "value": "pin", "computed": false, "updated_at": "2026-12-08T10:00:00Z" }
            ] }),
        ),
        _ => no_route(),
    }));
    (fake, bodies)
}

#[test]
fn a_property_is_put_with_its_value_and_type() {
    let (fake, bodies) = property_fake();
    let server = connect(&fake);
    server.set_property(ITEM, "split.count", &serde_json::json!(2)).unwrap();
    server.set_property(ITEM, "split.name", &serde_json::json!("pin")).unwrap();
    server.set_property(ITEM, "split.list", &serde_json::json!([1, 2])).unwrap();
    server.set_property(ITEM, "split body", &serde_json::json!(2)).unwrap();
    server.set_property(ITEM, "a/b", &serde_json::json!(2)).unwrap();
    let got = bodies.lock().unwrap().clone();
    assert_eq!(got[0], serde_json::json!({ "value": 2, "value_type": "number" }));
    assert_eq!(got[1], serde_json::json!({ "value": "pin", "value_type": "text" }));
    assert_eq!(got[2], serde_json::json!({ "value": [1, 2], "value_type": "json" }));
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.contains(&format!("PUT /items/{ITEM}/properties/split.count")), "{seen:?}");
    assert!(seen.contains(&format!("PUT /items/{ITEM}/properties/split%20body")), "{seen:?}");
    assert!(seen.contains(&format!("PUT /items/{ITEM}/properties/a%2Fb")), "a key is one path segment: {seen:?}");
}

#[test]
fn properties_are_read_by_key() {
    let (fake, _) = property_fake();
    let server = connect(&fake);
    let got = server.properties(ITEM).unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got.get("split.count"), Some(&serde_json::json!(2)));
    assert_eq!(got.get("split body"), Some(&serde_json::json!("pin")));
}

#[test]
fn an_unknown_item_has_no_property_to_set() {
    let (fake, _) = property_fake();
    let server = connect(&fake);
    let unknown = "99999999-9999-4999-8999-999999999999";
    assert!(matches!(server.set_property(unknown, "split.count", &serde_json::json!(2)), Err(ServerError::NotFound(_))));
}

#[test]
fn without_version_references_a_check_in_sends_no_links_and_reads_none() {
    let (fake, bodies) = reference_fake(None);
    let server = connect(&fake);
    assert!(server.features().is_empty());
    assert!(!server.keeps_links());

    let holder = server.holder("PC-A");
    let v = server.check_in(ITEM, V2, b"new", &holder, &[link(PART_A, PART_A_V)], false).unwrap();
    assert!(v.links.is_empty());
    let body = bodies.lock().unwrap()[0].clone();
    assert!(body.get("references").is_none(), "{body}");
    assert!(body.get("links").is_none(), "{body}");

    assert!(server.item(ITEM).unwrap().current.links.is_empty());
    assert!(server.items().unwrap()[0].current.links.is_empty());
    assert!(server.versions(ITEM).unwrap().iter().all(|v| v.links.is_empty()));
    let seen = fake.seen.lock().unwrap().clone();
    assert!(!seen.iter().any(|s| s.contains("/references")), "{seen:?}");
    upstream_only(&fake);
}

#[test]
fn with_version_references_one_version_is_read_by_its_own_route() {
    let (fake, _) = reference_fake(Some(&["version_references"]));
    let server = connect(&fake);
    let v1 = server.version_of(ITEM, V1).unwrap();
    assert_eq!((v1.number, v1.item.as_str()), (1, ITEM));
    assert!(v1.links.is_empty());
    let v2 = server.version_of(ITEM, V2).unwrap();
    assert_eq!(v2.links, vec![link(PART_A, PART_A_V), link(PART_B, PART_B_V)]);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{V1}")), 1, "{seen:?}");
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/versions")), 0, "{seen:?}");

    // A JSON 404 on the route: the version does not exist. No list read.
    let unknown = "99999999-9999-4999-8999-999999999999";
    assert!(matches!(server.version_of(ITEM, unknown), Err(ServerError::NotFound(_))));
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{unknown}")), 1, "{seen:?}");
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/versions")), 0, "{seen:?}");
}

#[test]
fn a_server_without_the_version_route_is_asked_once_then_the_items_list_is_used() {
    let fake = upstream_fake();
    let server = connect(&fake);
    assert_eq!(server.version_of(ITEM, V1).unwrap().number, 1);
    assert_eq!(server.version_of(ITEM, V2).unwrap().number, 2);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{V1}")), 1, "the first read asks the route: {seen:?}");
    assert_eq!(count(&seen, &format!("GET /versions/{V2}")), 0, "the missing route is remembered: {seen:?}");
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/versions")), 2, "{seen:?}");
    upstream_only(&fake);
}

#[test]
fn the_version_route_is_used_without_version_references_but_gives_no_links() {
    let (fake, _) = reference_fake(None);
    let server = connect(&fake);
    let v2 = server.version_of(ITEM, V2).unwrap();
    assert_eq!(v2.number, 2);
    assert!(v2.links.is_empty(), "no links without version_references");
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{V2}")), 1, "{seen:?}");
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/versions")), 0, "{seen:?}");
    assert!(!seen.iter().any(|s| s.contains("/references")), "{seen:?}");
}

#[test]
fn a_failed_capabilities_read_leaves_no_features() {
    let fake = serve(Arc::new(|_, p, _| if p == "/me" { me() } else { json(500, serde_json::json!({ "error": { "code": "db_error", "message": "boom" } })) }));
    let server = connect(&fake);
    assert!(server.features().is_empty());
    assert!(!server.keeps_links());
}

type Answer = (u16, Vec<(String, String)>, Vec<u8>);
type Routes = Arc<dyn Fn(&str, &str, &[u8]) -> Answer + Send + Sync>;

/// A server on 127.0.0.1 that answers each request from `routes` and records "METHOD path".
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

fn json(status: u16, body: serde_json::Value) -> Answer {
    (status, vec![("Content-Type".into(), "application/json".into())], body.to_string().into_bytes())
}

fn me() -> Answer {
    json(200, serde_json::json!({ "user": { "id": ME, "email": "me@scratch.test" } }))
}

fn sha(bytes: &[u8]) -> String {
    pdm_agent_core::hash::sha256_bytes(bytes)
}

fn serve(routes: Routes) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let routes = Arc::clone(&routes);
            let log = Arc::clone(&log);
            std::thread::spawn(move || answer(stream, &routes, &log));
        }
    });
    Fake { url, seen }
}

fn answer(mut stream: TcpStream, routes: &Routes, log: &Mutex<Vec<String>>) {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.lines();
    let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let (method, path) = (first[0].to_string(), first[1].to_string());
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.trim().parse::<usize>().unwrap_or(0))
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).unwrap_or_default();
    if path.starts_with("/auth/device/") {
        assert!(!head.to_ascii_lowercase().contains("authorization:"), "device sign-in requests carry no token");
    } else if path == "/capabilities" {
        assert!(!head.to_ascii_lowercase().contains("authorization:"), "the capabilities request carries no token");
    } else {
        assert!(head.contains("Bearer SECRET-"), "every other request carries a token");
    }
    log.lock().unwrap().push(format!("{method} {path}"));
    let (status, headers, out) = routes(&method, &path, &body);
    let mut reply = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", out.len());
    for (k, v) in headers {
        reply.push_str(&format!("{k}: {v}\r\n"));
    }
    reply.push_str("\r\n");
    let _ = stream.write_all(reply.as_bytes());
    let _ = stream.write_all(&out);
}

fn connect(fake: &Fake) -> HttpServer {
    HttpServer::connect(&fake.url, TOKEN, Duration::from_secs(2)).unwrap()
}

fn no_token(e: &ServerError) {
    assert!(!format!("{e} {e:?}").contains("SECRET"), "the token showed in an error: {e:?}");
}

#[test]
fn addresses_tokens_and_identity() {
    for url in ["http://pdm.example.com", "ftp://127.0.0.1", "http://127.0.0.1.example.com"] {
        let e = HttpServer::connect(url, TOKEN, Duration::from_secs(1)).err().unwrap();
        assert!(e.to_string().contains("https://"), "{e}");
        no_token(&e);
    }
    let fake = serve(Arc::new(|_, path, _| if path == "/me" { me() } else { json(404, serde_json::json!({})) }));
    assert!(HttpServer::connect(&fake.url, "  ", Duration::from_secs(1)).is_err());
    let server = connect(&fake);
    assert_eq!(server.holder("PC-A"), Holder { user: "me@scratch.test".into(), host: "PC-A".into() });

    // Acting as someone else, or from no workstation, is refused before anything is sent.
    let before = fake.seen.lock().unwrap().len();
    let other = Holder { user: "someone@else".into(), host: "PC-A".into() };
    assert!(matches!(server.check_out(ITEM, &other), Err(ServerError::Other(m)) if m.contains("can't act as")));
    assert!(server.release(ITEM, &Holder { user: "me@scratch.test".into(), host: " ".into() }).is_err());
    assert_eq!(fake.seen.lock().unwrap().len(), before);
}

#[test]
fn refusals_are_read_by_reason() {
    let fake = serve(Arc::new(|method, path, _| match (method, path) {
        (_, "/me") => me(),
        ("POST", p) if p.ends_with("/checkout") => json(
            409,
            serde_json::json!({
                "error": { "code": "conflict", "reason": "held_elsewhere", "message": "conflict: checked out by Other" },
                "lock": { "holder": { "email": "other@scratch.test" }, "workstation": "PC-9",
                          "acquired_at": "1970-01-01T00:01:40Z" }
            }),
        ),
        ("GET", p) if p == format!("/items/{ITEM}/versions") => json(200, serde_json::json!({ "versions": [detail(V2, 2, b"two"), detail(V1, 1, b"one")] })),
        ("GET", p) if p == format!("/items/{ITEM}") => json(
            200,
            serde_json::json!({ "file": { "filename": "part.sc" }, "path": "Job/part.sc", "head_version": detail(V2, 2, b"two"), "lease": null }),
        ),
        ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(b"new") } })),
        ("POST", p) if p.ends_with("/checkin") => json(
            409,
            serde_json::json!({ "error": { "code": "conflict", "reason": "stale_base",
                                           "message": "conflict: stale base version 1, current head is 2" } }),
        ),
        ("DELETE", _) => json(404, serde_json::json!({ "error": { "code": "not_found", "message": "not found: item" } })),
        _ => json(500, serde_json::json!({ "error": { "code": "db_error", "message": "boom" } })),
    }));
    let server = connect(&fake);
    let me = server.holder("PC-A");
    match server.check_out(ITEM, &me) {
        Err(ServerError::LeasedByOther(l)) => {
            assert_eq!(l.holder, Holder { user: "other@scratch.test".into(), host: "PC-9".into() });
            assert_eq!(l.since, 100);
        }
        other => panic!("{other:?}"),
    }
    match server.check_in(ITEM, V1, b"new", &me, &[], false) {
        Err(ServerError::StaleBase { base, current }) => {
            assert_eq!(base, V1);
            assert_eq!(current.number, 2);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(server.release(ITEM, &me), Err(ServerError::NotFound(_))));
    let e = server.versions("99999999-9999-9999-9999-999999999999").err().unwrap();
    assert!(matches!(e, ServerError::Unavailable(_)), "{e:?}");
    no_token(&e);
    // Ids that aren't the server's are refused before anything is sent.
    assert!(matches!(server.item("../me"), Err(ServerError::NotFound(_))));
}

#[test]
fn path_check_reads_the_items_by_path_answers() {
    let fake = serve(Arc::new(|method, path, _| match (method, path) {
        (_, "/me") => me(),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/here.sc") => {
            json(200, serde_json::json!({ "item": { "id": ITEM, "owner_id": ME }, "head_version": { "id": V1 }, "path": "Job/here.sc" }))
        }
        ("GET", p) if p.starts_with("/items/by-path?path=Job/none.sc") => json(404, serde_json::json!({ "error": { "reason": "no_item" } })),
        ("GET", p) if p.starts_with("/items/by-path?path=Gone/part.sc") => {
            json(404, serde_json::json!({ "error": { "code": "not_found", "reason": "no_project", "message": "not found: project" } }))
        }
        ("GET", p) if p.starts_with("/items/by-path?path=Job/bad.sc") => {
            json(400, serde_json::json!({ "error": { "code": "bad_request", "message": "a name can't end in a dot" } }))
        }
        _ => json(500, serde_json::json!({})),
    }));
    let server = connect(&fake);
    let at = |text: &str| ProjectPath::new(text).unwrap();
    assert_eq!(server.path_check(&at("Job/here.sc")).unwrap(), PathCheck::Ok);
    assert_eq!(server.path_check(&at("Job/none.sc")).unwrap(), PathCheck::Ok, "no item yet, the path is fine");
    assert_eq!(server.path_check(&at("Gone/part.sc")).unwrap(), PathCheck::NoProject("Gone".into()));
    assert_eq!(server.path_check(&at("Job/bad.sc")).unwrap(), PathCheck::Refused("a name can't end in a dot".into()));
}

#[test]
fn a_file_in_the_local_root_is_refused_without_a_post_by_path() {
    use pdm_agent_core::workspace::WorkspaceError;
    let fake = serve(Arc::new(|method, path, _| match (method, path) {
        (_, "/me") => me(),
        ("GET", p) if p.starts_with("/items/by-path?path=root-file.sc") => {
            json(400, serde_json::json!({ "error": { "code": "bad_request", "message": "path \"root-file.sc\" needs a project and a file name" } }))
        }
        _ => json(500, serde_json::json!({})),
    }));
    let server = connect(&fake);
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("root-file.sc"), b"part").unwrap();
    let mut ws = Workspace::open(root.path(), &server, server.holder("PC-A")).unwrap();
    let e = ws.add(&ProjectPath::new("root-file.sc").unwrap()).unwrap_err();
    assert!(matches!(&e, WorkspaceError::NoProject { project, .. } if project.is_empty()), "{e}");
    assert!(e.to_string().contains("the local root"), "{e}");
    let seen = fake.seen.lock().unwrap();
    assert!(!seen.iter().any(|s| s == "POST /items/by-path"), "{seen:?}");
}

#[test]
fn not_checked_out_and_find() {
    let fake = serve(Arc::new(|method, path, _| match (method, path) {
        (_, "/me") => me(),
        ("GET", p) if p == format!("/items/{ITEM}/versions") => json(200, serde_json::json!({ "versions": [detail(V1, 1, b"one")] })),
        ("GET", p) if p == format!("/items/{ITEM}") => json(200, serde_json::json!({ "file": { "filename": "part.sc" } })),
        ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(b"new") } })),
        ("POST", "/items/by-path") => json(404, serde_json::json!({ "error": { "code": "not_found", "reason": "no_project", "message": "not found: project" } })),
        ("POST", _) => json(409, serde_json::json!({ "error": { "code": "conflict", "reason": "not_checked_out", "message": "conflict: no active checkout" } })),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/none.sc") => json(404, serde_json::json!({ "error": { "reason": "no_item" } })),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/proxy.sc") => json(404, serde_json::json!({ "error": { "message": "not here" } })),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/half.sc") => {
            json(200, serde_json::json!({ "item": { "id": ITEM, "owner_id": ME }, "head_version": null, "path": "Job/half.sc" }))
        }
        _ => json(500, serde_json::json!({})),
    }));
    let server = connect(&fake);
    let me = server.holder("PC-A");
    assert!(matches!(server.check_in(ITEM, V1, b"new", &me, &[], false), Err(ServerError::NotLeased)));
    assert_eq!(server.find(&ProjectPath::new("Job/none.sc").unwrap()).unwrap(), None);
    // Added but never checked in: absent to `find`.
    assert_eq!(server.find(&ProjectPath::new("Job/half.sc").unwrap()).unwrap(), None);
    // A 404 the server didn't explain (a proxy, an old server) is an error, not "absent".
    assert!(matches!(server.find(&ProjectPath::new("Job/proxy.sc").unwrap()), Err(ServerError::NotFound(_))));
    // Adding into a project the server doesn't have says so.
    match server.add(&ProjectPath::new("Nowhere/x.sc").unwrap(), b"x", &me, &[]) {
        Err(ServerError::Other(m)) => assert!(m.contains("isn't on the PDM server"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_name_the_agent_cant_hold_leaves_only_that_item_out_of_the_list() {
    let fake = serve(Arc::new(|_, path, _| match path {
        "/me" => me(),
        p if p.starts_with("/items/paths") => json(
            200,
            serde_json::json!({
                "items": [
                    { "item_id": ITEM, "path": "Job/part.sc", "head": detail(V1, 1, b"one"), "lock": null },
                    { "item_id": ITEM, "path": "Job: 12/part.sc", "head": detail(V2, 1, b"two"), "lock": null },
                    { "item_id": ITEM, "path": "Job/unversioned.sc", "head": null, "lock": null }
                ],
                "total": 3
            }),
        ),
        _ => json(404, serde_json::json!({})),
    }));
    let server = connect(&fake);
    let items = server.items().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path.as_str(), "Job/part.sc");
}

#[test]
fn redirects_are_not_followed() {
    let fake = serve(Arc::new(|_, path, _| match path {
        "/me" => me(),
        "/elsewhere" => json(200, serde_json::json!({})),
        _ => (302, vec![("Location".into(), "/elsewhere".into())], Vec::new()),
    }));
    let server = connect(&fake);
    let e = server.versions(ITEM).err().unwrap();
    assert!(e.to_string().contains("redirect"), "{e}");
    assert!(!fake.seen.lock().unwrap().iter().any(|r| r.contains("/elsewhere")));
}

#[test]
fn a_download_that_doesnt_match_its_digest_is_refused() {
    let fake = serve(Arc::new(|_, path, _| match path {
        "/me" => me(),
        p if p.ends_with("/blob") => (200, vec![("content-digest".into(), format!("sha-256={}", sha(b"what was stored")))], b"something else".to_vec()),
        _ => json(404, serde_json::json!({})),
    }));
    let server = connect(&fake);
    assert!(matches!(server.download(V1), Err(ServerError::HashMismatch { .. })));
}

#[test]
fn a_silent_server_is_unavailable_not_a_hang() {
    let fake = serve(Arc::new(|_, path, _| {
        if path != "/me" {
            std::thread::sleep(Duration::from_secs(5));
        }
        me()
    }));
    let server = HttpServer::connect(&fake.url, TOKEN, Duration::from_secs(1)).unwrap();
    let started = std::time::Instant::now();
    let e = server.versions(ITEM).err().unwrap();
    assert!(matches!(e, ServerError::Unavailable(_)), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(4));
    no_token(&e);
    // Nothing listening at all.
    let e = HttpServer::connect("http://127.0.0.1:9", TOKEN, Duration::from_secs(1)).err().unwrap();
    assert!(matches!(e, ServerError::Unavailable(_)), "{e:?}");
    no_token(&e);
}

/// A device sign-in that is pending twice, then approved; the new token is tried with `/me`
/// and kept, and the earlier token is revoked.
#[test]
fn device_sign_in_is_approved_kept_and_replaces_the_earlier_one() {
    use pdm_agent_http::tokens::{MemoryTokenStore, StoredToken, TokenStore};
    let polls = Arc::new(Mutex::new(0));
    let p = Arc::clone(&polls);
    let fake = serve(Arc::new(move |method, path, body| match (method, path) {
        ("POST", "/auth/device/start") => {
            let v: serde_json::Value = serde_json::from_slice(body).unwrap();
            assert_eq!(v["client"], "pdm-agent on PC-A");
            json(200, serde_json::json!({ "device_code": "DEVICE-SECRET", "user_code": "BCDF-GHJK", "interval": 1, "expires_in": 600 }))
        }
        ("POST", "/auth/device/token") => {
            let v: serde_json::Value = serde_json::from_slice(body).unwrap();
            assert_eq!(v["device_code"], "DEVICE-SECRET");
            let mut n = p.lock().unwrap();
            *n += 1;
            if *n < 3 {
                json(409, serde_json::json!({ "error": { "reason": "authorization_pending", "message": "waiting" } }))
            } else {
                json(200, serde_json::json!({ "token": "SECRET-NEW", "expires_at": "2027-02-22T00:00:00Z", "user": { "email": "me@scratch.test" } }))
            }
        }
        (_, "/me") => me(),
        ("POST", "/auth/logout") => json(200, serde_json::json!({})),
        _ => json(404, serde_json::json!({})),
    }));
    let mut shown = Vec::new();
    let token = pdm_agent_http::device_sign_in(&fake.url, "pdm-agent on PC-A", Duration::from_secs(2), &mut |code, address| {
        shown.push((code.to_string(), address.to_string()));
    })
    .unwrap();
    assert_eq!(shown, vec![("BCDF-GHJK".to_string(), format!("{}/?device=BCDF-GHJK", fake.url))]);
    assert_eq!(token, StoredToken { token: "SECRET-NEW".into(), user: "me@scratch.test".into(), expires_at: Some("2027-02-22T00:00:00Z".into()) });
    assert_eq!(*polls.lock().unwrap(), 3);

    let store = MemoryTokenStore::default();
    store.put(&fake.url, &StoredToken { token: TOKEN.into(), user: "me@scratch.test".into(), expires_at: None }).unwrap();
    assert_eq!(pdm_agent_http::keep_sign_in(&store, &fake.url, &token, Duration::from_secs(2)).unwrap(), None);
    assert_eq!(store.get(&fake.url).unwrap(), Some(token.clone()));
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen.iter().filter(|s| *s == "POST /auth/logout").count(), 1, "the earlier token is revoked: {seen:?}");
    // Keeping the same token again revokes nothing.
    assert_eq!(pdm_agent_http::keep_sign_in(&store, &fake.url, &token, Duration::from_secs(2)).unwrap(), None);
    assert_eq!(fake.seen.lock().unwrap().iter().filter(|s| *s == "POST /auth/logout").count(), 1);
}

/// A store that refuses to keep anything, as a locked vault might.
struct RefusingStore;

impl pdm_agent_http::tokens::TokenStore for RefusingStore {
    fn get(&self, _: &str) -> Result<Option<pdm_agent_http::tokens::StoredToken>, String> {
        Ok(None)
    }
    fn put(&self, _: &str, _: &pdm_agent_http::tokens::StoredToken) -> Result<(), String> {
        Err("the vault refused".into())
    }
    fn delete(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// A new token that can't be kept is revoked, not left live; so is one whose `/me` check fails.
#[test]
fn a_token_that_cant_be_kept_is_revoked() {
    use pdm_agent_http::tokens::StoredToken;
    let me_ok = Arc::new(Mutex::new(true));
    let m = Arc::clone(&me_ok);
    let fake = serve(Arc::new(move |method, path, _| match (method, path) {
        ("POST", "/auth/device/start") => {
            json(200, serde_json::json!({ "device_code": "D", "user_code": "BCDF-GHJK", "interval": 1, "expires_in": 600 }))
        }
        ("POST", "/auth/device/token") => json(200, serde_json::json!({ "token": "SECRET-NEW", "user": { "email": "me@scratch.test" } })),
        (_, "/me") if *m.lock().unwrap() => me(),
        (_, "/me") => json(500, serde_json::json!({ "error": { "message": "broken" } })),
        ("POST", "/auth/logout") => json(200, serde_json::json!({})),
        _ => json(404, serde_json::json!({})),
    }));
    let logouts = || fake.seen.lock().unwrap().iter().filter(|s| *s == "POST /auth/logout").count();

    let token = StoredToken { token: "SECRET-NEW".into(), user: "me@scratch.test".into(), expires_at: None };
    let e = pdm_agent_http::keep_sign_in(&RefusingStore, &fake.url, &token, Duration::from_secs(2)).unwrap_err();
    assert!(e.contains("the vault refused") && e.contains("revoked"), "{e}");
    assert!(!e.contains("SECRET"), "{e}");
    assert_eq!(logouts(), 1);

    *me_ok.lock().unwrap() = false;
    assert!(pdm_agent_http::device_sign_in(&fake.url, "c", Duration::from_secs(2), &mut |_, _| {}).is_err());
    assert_eq!(logouts(), 2, "the token whose /me check failed is revoked");
}

/// Refused in the portal, expired, and a code the agent won't put in an address.
#[test]
fn device_sign_in_refused_expired_or_odd() {
    let start = |code: &str| json(200, serde_json::json!({ "device_code": "D", "user_code": code, "interval": 1, "expires_in": 600 }));
    let denied = serve(Arc::new(move |_, path, _| match path {
        "/auth/device/start" => start("BCDF-GHJK"),
        _ => json(403, serde_json::json!({ "error": { "message": "refused" } })),
    }));
    let e = pdm_agent_http::device_sign_in(&denied.url, "c", Duration::from_secs(2), &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("refused in the portal"), "{e}");

    let expired = serve(Arc::new(move |_, path, _| match path {
        "/auth/device/start" => start("BCDF-GHJK"),
        _ => json(404, serde_json::json!({ "error": { "reason": "expired", "message": "gone" } })),
    }));
    let e = pdm_agent_http::device_sign_in(&expired.url, "c", Duration::from_secs(2), &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("expired"), "{e}");

    let odd = serve(Arc::new(move |_, _, _| start("../evil?x=1")));
    let mut shown = false;
    let e = pdm_agent_http::device_sign_in(&odd.url, "c", Duration::from_secs(2), &mut |_, _| shown = true).unwrap_err();
    assert!(!shown && e.to_string().contains("isn't one the agent expects"), "{e}");
}

/// The always-running agent's periodic check: fine while `/me` answers for the same user; a
/// revoked token is `SignInRefused` (not a generic error); a server that stops answering is
/// `Unavailable` within the check's own limit, not the request timeout.
#[test]
fn the_periodic_check_tells_refused_from_unreachable() {
    let state = Arc::new(Mutex::new("ok"));
    let s = Arc::clone(&state);
    let fake = serve(Arc::new(move |_, path, _| match (path, *s.lock().unwrap()) {
        ("/me", "ok") => me(),
        ("/me", "revoked") => json(401, serde_json::json!({ "error": { "message": "invalid token" } })),
        ("/me", "someone else") => json(200, serde_json::json!({ "user": { "id": ME, "email": "other@scratch.test" } })),
        ("/me", _) => {
            std::thread::sleep(Duration::from_secs(5));
            me()
        }
        _ => json(404, serde_json::json!({})),
    }));
    let server = HttpServer::connect(&fake.url, TOKEN, Duration::from_secs(2)).unwrap();
    server.check().unwrap();

    *state.lock().unwrap() = "revoked";
    let e = server.check().err().unwrap();
    assert_eq!(e, ServerError::SignInRefused);
    assert!(e.to_string().contains("pdm-agent sign-in"), "{e}");
    no_token(&e);

    *state.lock().unwrap() = "someone else";
    assert!(matches!(server.check(), Err(ServerError::Other(m)) if m.contains("other@scratch.test")));

    *state.lock().unwrap() = "hung";
    let started = std::time::Instant::now();
    assert!(matches!(server.check(), Err(ServerError::Unavailable(_))));
    assert!(started.elapsed() < Duration::from_secs(4), "the check gave up within its limit: {:?}", started.elapsed());

    // Any request refused with 401 is the same distinct error.
    *state.lock().unwrap() = "ok";
    let revoked = serve(Arc::new(|_, path, _| if path == "/me" { me() } else { json(401, serde_json::json!({})) }));
    let s2 = HttpServer::connect(&revoked.url, TOKEN, Duration::from_secs(2)).unwrap();
    assert_eq!(s2.item(ITEM).err().unwrap(), ServerError::SignInRefused);
}

/// `GET /capabilities`: the answer for each kind of server, and an address nothing listens on.
#[test]
fn capabilities_are_read_without_a_token_and_never_fail_loudly() {
    let example = serde_json::json!({ "api": 1, "version": "0.1.0", "features": ["company_sign_in", "events_stream", "laser_nests", "nc_programs"] });
    let known = serve(Arc::new(move |_, path, _| if path == "/capabilities" { json(200, example.clone()) } else { json(404, serde_json::json!({})) }));
    match pdm_agent_http::read_capabilities(&known.url, Duration::from_secs(2)) {
        pdm_agent_http::CapabilitiesRead::Known(c) => {
            assert_eq!(c.api, Some(1));
            assert_eq!(c.features, vec!["company_sign_in", "events_stream", "laser_nests", "nc_programs"]);
        }
        other => panic!("{other:?}"),
    }
    assert!(known.seen.lock().unwrap().contains(&"GET /capabilities".to_string()));

    let missing = serve(Arc::new(|_, _, _| json(404, serde_json::json!({ "error": { "code": "not_found" } }))));
    assert_eq!(pdm_agent_http::read_capabilities(&missing.url, Duration::from_secs(2)), pdm_agent_http::CapabilitiesRead::NotOffered);

    // A fork without the route answers 401 to an unknown path when no token is sent.
    let unauthorized = serve(Arc::new(|_, _, _| json(401, serde_json::json!({ "error": { "code": "auth_failed", "message": "sign in" } }))));
    assert_eq!(pdm_agent_http::read_capabilities(&unauthorized.url, Duration::from_secs(2)), pdm_agent_http::CapabilitiesRead::NotOffered);

    let broken = serve(Arc::new(|_, _, _| json(500, serde_json::json!({}))));
    match pdm_agent_http::read_capabilities(&broken.url, Duration::from_secs(2)) {
        pdm_agent_http::CapabilitiesRead::Unknown(why) => assert!(why.contains("500"), "{why}"),
        other => panic!("{other:?}"),
    }

    let not_json = serve(Arc::new(|_, _, _| (200, vec![("Content-Type".into(), "text/plain".into())], b"not json".to_vec())));
    assert!(matches!(pdm_agent_http::read_capabilities(&not_json.url, Duration::from_secs(2)), pdm_agent_http::CapabilitiesRead::Unknown(_)));

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    assert!(matches!(
        pdm_agent_http::read_capabilities(&format!("http://{addr}"), Duration::from_secs(2)),
        pdm_agent_http::CapabilitiesRead::Unknown(_)
    ));
}

const NEST: &str = "55555555-5555-5555-5555-555555555555";
const NO_NEST: &str = "66666666-6666-6666-6666-666666666666";

#[test]
fn a_nest_and_its_sheet_dxf_come_from_the_laser_nest_routes() {
    let fake = serve(Arc::new(|method, path, _| match (method, path) {
        (_, "/me") => me(),
        ("GET", p) if p == format!("/laser-nests/{NEST}") => json(
            200,
            serde_json::json!({
                "detail": {
                    "nest": { "id": NEST, "name": "Panel A", "status": "completed", "thickness_mm": 19.05, "material": "Birch ply" },
                    "sheets": [
                        { "sheet_index": 2, "dxf_sha": "c3" },
                        { "sheet_index": 0, "dxf_sha": null },
                        { "sheet_index": 1, "dxf_sha": "b2" }
                    ]
                }
            }),
        ),
        ("GET", p) if p == format!("/laser-nests/{NEST}/sheets/1/dxf") => (200, Vec::new(), b"0\r\nSECTION\r\n\0DXF bytes\r\n".to_vec()),
        ("GET", p) if p == format!("/laser-nests/{NO_NEST}") => json(404, serde_json::json!({ "error": { "code": "not_found", "message": "not found: laser nest" } })),
        _ => json(500, serde_json::json!({})),
    }));
    let server = connect(&fake);
    let info = server.nest(NEST).unwrap();
    assert_eq!(
        info,
        pdm_agent_core::server::NestInfo {
            id: NEST.into(),
            name: "Panel A".into(),
            status: "completed".into(),
            thickness_mm: Some(19.05),
            material: Some("Birch ply".into()),
            sheet_mounts: vec![None, None],
            sheets: vec![1, 2],
        }
    );
    let dxf = server.nest_sheet_dxf(NEST, 1).unwrap();
    assert_eq!(dxf, b"0\r\nSECTION\r\n\0DXF bytes\r\n".to_vec(), "the body comes back unchanged");
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.contains(&format!("GET /laser-nests/{NEST}")), "{seen:?}");
    assert!(seen.contains(&format!("GET /laser-nests/{NEST}/sheets/1/dxf")), "{seen:?}");
    assert!(matches!(server.nest(NO_NEST), Err(ServerError::NotFound(_))));
}

/// The number of requests in `seen` that are exactly `what`.
fn count(seen: &[String], what: &str) -> usize {
    seen.iter().filter(|s| s.as_str() == what).count()
}

#[test]
fn an_upstream_item_and_its_versions_come_from_upstream_answers() {
    let fake = upstream_fake();
    let server = connect(&fake);
    let item = server.item(ITEM).unwrap();
    assert_eq!(item.path.as_str(), "Job/part.sc");
    assert_eq!(item.current.id, V2);
    assert_eq!(item.current.number, 2);
    assert_eq!(item.current.item, ITEM);
    assert_eq!(item.current.sha256, sha(b"two"));
    assert_eq!(item.current.size, 3);
    assert_eq!(item.current.by, Holder { user: "Me Myself".into(), host: String::new() });
    assert!(item.current.links.is_empty());
    assert!(item.lease.is_none());
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{V2}")), 0, "{seen:?}");

    // The answer is remembered: no second request for the version route.
    server.item(ITEM).unwrap();
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /versions/{V2}")), 0, "{seen:?}");

    let numbers: Vec<u32> = server.versions(ITEM).unwrap().iter().map(|v| v.number).collect();
    assert_eq!(numbers, vec![1, 2]);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/history")), 0, "{seen:?}");

    assert_eq!(server.version_of(ITEM, V1).unwrap().number, 1);
    assert!(matches!(server.version_of(ITEM, "99999999-9999-9999-9999-999999999999"), Err(ServerError::NotFound(_))));
    assert!(!server.keeps_links());
    assert_eq!(server.download(V1).unwrap(), b"one".to_vec());
    upstream_only(&fake);
}

#[test]
fn upstream_versions_without_an_item_read_first() {
    let fake = upstream_fake();
    let server = connect(&fake);
    let numbers: Vec<u32> = server.versions(ITEM).unwrap().iter().map(|v| v.number).collect();
    assert_eq!(numbers, vec![1, 2]);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/history")), 0, "{seen:?}");
    assert_eq!(count(&seen, &format!("GET /items/{ITEM}/versions")), 1, "{seen:?}");
}

#[test]
fn an_upstream_item_with_no_path_is_todays_error() {
    let fake = upstream_fake_with(None, serde_json::json!({ "items": [], "total": 0 }));
    let server = connect(&fake);
    match server.item(ITEM) {
        Err(ServerError::NotFound(m)) => assert!(m.contains("has no project path"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn find_and_items_read_upstream_answers() {
    let fake = upstream_fake();
    let server = connect(&fake);
    let found = server.find(&ProjectPath::new("Job/part.sc").unwrap()).unwrap().expect("the item is there");
    assert_eq!(found.current.number, 2);
    let items = server.items().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path.as_str(), "Job/part.sc");
    assert_eq!(items[0].current.number, 2);
    assert_eq!(items[0].current.by.user, "Me Myself");
    upstream_only(&fake);
}

#[test]
fn an_upstream_check_in_makes_its_version_from_the_reply() {
    let fake = upstream_fake();
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let v = server.check_in(ITEM, V2, b"new", &holder, &[], false).unwrap();
    assert_eq!(v.id, V3);
    assert_eq!(v.number, 3);
    assert_eq!(v.item, ITEM);
    assert_eq!(v.sha256, sha(b"new"));
    assert_eq!(v.size, 3);
    assert_eq!(v.by, holder);
    assert!(v.links.is_empty());
    upstream_only(&fake);
}

#[test]
fn a_restore_on_upstream_puts_the_version_back() {
    use pdm_agent_core::workspace::Workspace;
    let dir = tempfile::tempdir().unwrap();
    let fake = upstream_fake();
    let server = connect(&fake);
    let mut ws = Workspace::open(dir.path(), &server, server.holder("PC-A")).unwrap();
    let path = ProjectPath::new("Job/part.sc").unwrap();
    ws.check_out(&path).unwrap();
    let local = path.to_local(dir.path());
    assert_eq!(std::fs::read(&local).unwrap(), b"two".to_vec());
    std::fs::write(&local, b"changed").unwrap();
    let kept = ws.undo_check_out(&path, true).unwrap().expect("the changed file is kept");
    assert_eq!(std::fs::read(&local).unwrap(), b"two".to_vec());
    assert_eq!(std::fs::read(&kept).unwrap(), b"changed".to_vec());
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.iter().any(|s| s.starts_with("DELETE ") && s.contains("/checkout")), "{seen:?}");
    upstream_only(&fake);
}

const POST_ITEM: &str = "66666666-7777-6666-7777-666666666666";
const POST_V: &str = "66666666-aaaa-6666-aaaa-666666666666";
const TPL_ITEM: &str = "99999999-6666-6666-6666-666666666666";
const TPL_V: &str = "99999999-aaaa-6666-aaaa-666666666666";
const JOB: &str = "CAM/Plate/Plate.camproj";
const MACHINE: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const PROGRAM: &str = "cccccccc-0000-4000-8000-000000000001";
/// 2025-12-08T10:00:00Z.
const AT: u64 = 1_765_188_000;

/// Upstream's CAM routes. The fake keeps what the agent makes, and the body of each POST.
#[derive(Default)]
struct Cam {
    setups: Vec<serde_json::Value>,
    projects: Vec<serde_json::Value>,
    machines: Vec<serde_json::Value>,
    programs: Vec<serde_json::Value>,
    releases: Vec<serde_json::Value>,
    /// `GET /nc-programs/{id}` answers (upstream PR #107). Without it the route is not there.
    program_route: bool,
    /// The answer to `POST /cam-projects/{id}/events`, when set.
    event_answer: Option<Answer>,
    /// The answer to `POST /nc-programs/{id}/floor-edits`, when set.
    floor_answer: Option<Answer>,
    /// "METHOD path" and the JSON body of each POST.
    posted: Vec<(String, serde_json::Value)>,
    made: u32,
}

/// The next id the fake makes: bbbbbbbb-0000-4000-8000-000000000001, then ...002, and so on.
fn new_id(c: &mut Cam) -> String {
    c.made += 1;
    format!("bbbbbbbb-0000-4000-8000-{:012}", c.made)
}

fn cam_fake(cam: &Arc<Mutex<Cam>>) -> Fake {
    let cam = Arc::clone(cam);
    serve(Arc::new(move |method, path, body| {
        let mut c = cam.lock().unwrap();
        let sent: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
        if method == "POST" {
            c.posted.push((format!("{method} {path}"), sent.clone()));
        }
        match (method, path) {
            (_, "/me") => me(),
            ("GET", "/cam-projects") => json(200, serde_json::json!({ "cam_projects": c.projects })),
            ("GET", "/mfg-setups") => json(200, serde_json::json!({ "mfg_setups": c.setups })),
            ("GET", "/machines") => json(200, serde_json::json!({ "machines": c.machines })),
            ("GET", "/nc-programs") => json(200, serde_json::json!({ "nc_programs": c.programs })),
            ("POST", "/mfg-setups") => {
                let row = serde_json::json!({ "id": new_id(&mut c), "item_id": sent["item_id"], "name": sent["name"], "created_at": "2026-12-08T10:00:00Z" });
                c.setups.insert(0, row.clone());
                json(200, serde_json::json!({ "mfg_setup": row }))
            }
            ("POST", "/cam-projects") => {
                let row = serde_json::json!({ "id": new_id(&mut c), "mfg_setup_id": sent["mfg_setup_id"], "name": sent["name"], "created_at": "2026-12-08T10:00:00Z" });
                c.projects.insert(0, row.clone());
                json(200, serde_json::json!({ "cam_project": row }))
            }
            ("POST", p) if p.starts_with("/cam-projects/") && p.ends_with("/events") => {
                // Upstream checks that `sha256` is the digest of `file_version_id`.
                if sent["file_version_id"] == V2 && sent["sha256"] != sha(b"two") {
                    json(422, serde_json::json!({ "error": { "code": "validation", "reason": null, "message": "validation error: the sha256 is not the digest of the version" } }))
                } else {
                    c.event_answer.clone().unwrap_or_else(|| json(200, serde_json::json!({ "event": { "id": sent["id"] }, "duplicate": false })))
                }
            }
            ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(body) } })),
            ("POST", "/nc-programs") => json(200, serde_json::json!({ "nc_program": { "id": sent["id"] }, "duplicate": false })),
            ("POST", p) if p.starts_with("/nc-programs/") && p.ends_with("/floor-edits") => {
                c.floor_answer.clone().unwrap_or_else(|| json(200, serde_json::json!({ "floor_edit": { "id": sent["id"] }, "duplicate": false })))
            }
            ("GET", p) if p == format!("/items/{POST_ITEM}/versions") => json(200, serde_json::json!({ "versions": [detail(POST_V, 1, b"post")] })),
            ("GET", p) if p == format!("/items/{TPL_ITEM}/versions") => json(200, serde_json::json!({ "versions": [detail(TPL_V, 1, b"template")] })),
            ("GET", p) if p.starts_with("/nc-programs/") && p.ends_with("/releases") => json(200, serde_json::json!({ "releases": c.releases })),
            ("GET", p) if p.starts_with("/nc-programs/") && p.ends_with("/file") => (200, Vec::new(), b"G0 X0".to_vec()),
            ("GET", p) if p.starts_with("/nc-programs/") && c.program_route => {
                let id = &p["/nc-programs/".len()..];
                match c.programs.iter().find(|r| r["id"] == id) {
                    Some(r) => json(200, serde_json::json!({ "nc_program": r })),
                    None => json(404, serde_json::json!({ "error": { "code": "not_found", "reason": null, "message": "not found: NC program" } })),
                }
            }
            _ => no_route(),
        }
    }))
}

/// A CAM record of `JOB` for the piece `ITEM` version `V2`, with one post and the shop check.
fn cam_record(event: CamEvent) -> CamRecord {
    CamRecord {
        id: CamRecord::new_id(),
        event,
        job: ProjectPath::new(JOB).unwrap(),
        piece: Some(CamPieceRef { item: ITEM.into(), version: V2.into(), sha256: sha(b"two") }),
        posts: vec![CamFileRef { item: POST_ITEM.into(), number: 1, sha256: sha(b"post") }],
        machines: vec!["Router 1".into()],
        connector: "camcraft".into(),
        connector_version: "0.30.0".into(),
        shop_checked: true,
        warnings: Vec::new(),
        workstation: "PE-PC".into(),
        at: AT,
    }
}

fn built() -> CamRecord {
    cam_record(CamEvent::Built { template: Some(CamFileRef { item: TPL_ITEM.into(), number: 1, sha256: sha(b"template") }) })
}

fn posted_program(name: &str) -> CamRecord {
    cam_record(CamEvent::Posted { program: name.into(), sha256: sha(b"G0 X0"), size: 5, router_sheet: None })
}

/// A floor edit of `PROGRAM` by `os_user`, with the given changed lines and file time.
fn floor_record(lines: Option<Vec<EditLine>>, file_modified: Option<u64>, os_user: &str) -> CamRecord {
    cam_record(CamEvent::FloorEdit {
        program_record: PROGRAM.into(),
        file_name: "Plate.sbp".into(),
        sha256_before: sha(b"G0 X0"),
        sha256_after: sha(b"G0 X1"),
        size_after: 5,
        lines,
        added: Some(1),
        removed: Some(1),
        note: String::new(),
        os_user: os_user.into(),
        file_modified,
    })
}

/// The bodies of the POSTs whose "METHOD path" is exactly `what`.
fn bodies(cam: &Arc<Mutex<Cam>>, what: &str) -> Vec<serde_json::Value> {
    cam.lock().unwrap().posted.iter().filter(|(p, _)| p == what).map(|(_, b)| b.clone()).collect()
}

/// The body of the last POST whose "METHOD path" is exactly `what`.
fn body(cam: &Arc<Mutex<Cam>>, what: &str) -> serde_json::Value {
    bodies(cam, what).into_iter().last().expect(what)
}

/// The bodies of the CAM project events (`POST /cam-projects/{id}/events`), in order.
fn event_bodies(cam: &Arc<Mutex<Cam>>) -> Vec<serde_json::Value> {
    cam.lock().unwrap().posted.iter().filter(|(p, _)| p.starts_with("POST /cam-projects/") && p.ends_with("/events")).map(|(_, b)| b.clone()).collect()
}

/// The POSTs in order, as "METHOD path".
fn post_order(cam: &Arc<Mutex<Cam>>) -> Vec<String> {
    cam.lock().unwrap().posted.iter().map(|(p, _)| p.clone()).collect()
}

/// No request went to a `/cam/` route or to a fork history route. A missing `GET /versions/{id}` is asked once only.
fn upstream_only(fake: &Fake) {
    for s in fake.seen.lock().unwrap().iter() {
        let path = s.split(' ').nth(1).unwrap_or_default();
        assert!(!path.starts_with("/cam/"), "a /cam/ route: {s}");
        assert!(!path.contains("/history"), "a fork history route: {s}");
    }
    let probes = fake.seen.lock().unwrap().iter().filter(|s| {
        let parts: Vec<&str> = s.split(' ').nth(1).unwrap_or_default().split('/').collect();
        parts.len() == 3 && parts[1] == "versions"
    }).count();
    assert!(probes <= 1, "a missing version route is asked once only: {:?}", fake.seen.lock().unwrap());
}

/// Cam state with one project and four NC programs (one has no file), and three releases.
fn program_cam() -> Cam {
    Cam {
        projects: vec![serde_json::json!({ "id": "eeeeeeee-0000-4000-8000-000000000001", "mfg_setup_id": "dddddddd-0000-4000-8000-000000000001", "name": JOB, "created_at": "2026-12-01T10:00:00Z" })],
        programs: vec![
            serde_json::json!({ "id": "cccccccc-0000-4000-8000-000000000002", "cam_project_id": null, "file_name": null, "gcode_sha256": sha(b"b"), "released": false, "released_at": "2026-12-03T10:00:00Z", "outdated": false, "created_at": "2026-12-02T10:00:00Z" }),
            serde_json::json!({ "id": "cccccccc-0000-4000-8000-000000000003", "cam_project_id": "eeeeeeee-0000-4000-8000-000000000001", "file_name": "Plate.sbp", "gcode_sha256": sha(b"c"), "released": true, "released_at": "2026-12-04T10:00:00Z", "outdated": true, "created_at": "2026-12-03T10:00:00Z" }),
            serde_json::json!({ "id": "cccccccc-0000-4000-8000-000000000001", "cam_project_id": "ffffffff-0000-4000-8000-000000000009", "file_name": "Old.sbp", "gcode_sha256": sha(b"a"), "released": false, "released_at": null, "outdated": false, "created_at": "2026-12-01T10:00:00Z" }),
            serde_json::json!({ "id": "cccccccc-0000-4000-8000-000000000004", "cam_project_id": "eeeeeeee-0000-4000-8000-000000000001", "file_name": "NoFile.sbp", "gcode_sha256": null, "released": false, "released_at": null, "outdated": false, "created_at": "2026-12-05T10:00:00Z" }),
        ],
        releases: vec![
            serde_json::json!({ "action": "released", "note": "first", "by_name": "PE One", "at": "2026-12-04T09:00:00Z" }),
            serde_json::json!({ "action": "withdrawn", "note": "", "by_name": "PE One", "at": "2026-12-04T09:30:00Z" }),
            serde_json::json!({ "action": "released", "note": "again", "by_name": "PE Two", "at": "2026-12-04T10:00:00Z" }),
        ],
        ..Cam::default()
    }
}

#[test]
fn a_built_record_makes_its_setup_project_and_event_once() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    assert!(!server.record_cam(&built(), None).unwrap());
    assert_eq!(post_order(&cam), vec!["POST /mfg-setups", "POST /cam-projects", "POST /cam-projects/bbbbbbbb-0000-4000-8000-000000000002/events"]);
    let setup = body(&cam, "POST /mfg-setups");
    assert_eq!(setup["item_id"], ITEM);
    assert_eq!(setup["file_version_id"], V2);
    assert_eq!(setup["name"], JOB);
    let project = body(&cam, "POST /cam-projects");
    assert_eq!(project["mfg_setup_id"], "bbbbbbbb-0000-4000-8000-000000000001");
    assert_eq!(project["name"], JOB);
    assert_eq!(project["generator"], "camcraft");
    assert_eq!(project["generator_version"], "0.30.0");
    let event = body(&cam, "POST /cam-projects/bbbbbbbb-0000-4000-8000-000000000002/events");
    assert_eq!(event["event"], "built");
    assert_eq!(event["item_id"], ITEM);
    assert_eq!(event["file_version_id"], V2);
    assert_eq!(event["sha256"], sha(b"two"));
    assert_eq!(event["happened_at"], AT);
    assert_eq!(event["warnings"], serde_json::json!([]));
    assert_eq!(
        event["inputs"],
        serde_json::json!([
            { "role": "post", "item_id": POST_ITEM, "file_version_id": POST_V, "sha256": sha(b"post") },
            { "role": "template", "item_id": TPL_ITEM, "file_version_id": TPL_V, "sha256": sha(b"template") }
        ])
    );

    // A second record on the same connection reuses the setup and the project.
    assert!(!server.record_cam(&built(), None).unwrap());
    let seen = post_order(&cam);
    assert_eq!(seen.iter().filter(|p| *p == "POST /mfg-setups").count(), 1);
    assert_eq!(seen.iter().filter(|p| *p == "POST /cam-projects").count(), 1);
    assert_eq!(event_bodies(&cam).len(), 2);

    // A new connection finds the project by its name.
    let again = connect(&fake);
    assert!(!again.record_cam(&built(), None).unwrap());
    let seen = post_order(&cam);
    assert_eq!(seen.iter().filter(|p| *p == "POST /mfg-setups").count(), 1);
    assert_eq!(seen.iter().filter(|p| *p == "POST /cam-projects").count(), 1);
    assert_eq!(event_bodies(&cam).len(), 3);
    upstream_only(&fake);
}

#[test]
fn a_setup_left_without_a_project_is_used_again() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    cam.lock().unwrap().setups = vec![serde_json::json!({ "id": "dddddddd-0000-4000-8000-000000000001", "item_id": ITEM, "name": JOB, "created_at": "2026-12-08T09:00:00Z" })];
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    assert!(!server.record_cam(&built(), None).unwrap());
    let seen = post_order(&cam);
    assert!(!seen.iter().any(|p| p == "POST /mfg-setups"), "{seen:?}");
    assert_eq!(seen.iter().filter(|p| *p == "POST /cam-projects").count(), 1);
    assert_eq!(body(&cam, "POST /cam-projects")["mfg_setup_id"], "dddddddd-0000-4000-8000-000000000001");
    upstream_only(&fake);
}

#[test]
fn a_posted_program_is_uploaded_then_recorded_with_its_check_and_machine() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    cam.lock().unwrap().machines = vec![serde_json::json!({ "id": MACHINE, "name": "Router 1" })];
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let first = posted_program("CAM/Plate/Plate.sbp");
    let first_id = first.id.clone();
    server.record_cam(&first, Some(b"G0 X0")).unwrap();
    let seen = fake.seen.lock().unwrap().clone();
    let blob = seen.iter().position(|s| s == "PUT /blobs").expect("the program is uploaded");
    let program = seen.iter().position(|s| s == "POST /nc-programs").expect("the program is recorded");
    assert!(blob < program, "{seen:?}");
    let record = body(&cam, "POST /nc-programs");
    assert_eq!(record["id"], first_id);
    assert_eq!(record["item_id"], ITEM);
    assert_eq!(record["file_version_id"], V2);
    assert_eq!(record["mfg_setup_id"], "bbbbbbbb-0000-4000-8000-000000000001");
    assert_eq!(record["cam_project_id"], "bbbbbbbb-0000-4000-8000-000000000002");
    assert_eq!(record["machine_id"], MACHINE);
    assert_eq!(record["gcode_sha256"], sha(b"G0 X0"));
    assert_eq!(record["file_name"], "Plate.sbp");
    assert_eq!(record["generator"], "camcraft");
    assert_eq!(record["warnings"], serde_json::json!([]));
    assert_eq!(record["inputs"], serde_json::json!([{ "role": "post", "item_id": POST_ITEM, "file_version_id": POST_V, "sha256": sha(b"post") }]));
    assert_eq!(record["checks"], serde_json::json!([{ "name": "shop_files", "passed": true, "detail": "Checked 1 shop file." }]));

    // A machine the server does not have is sent with no id.
    let mut other = posted_program("CAM/Plate/Plate.sbp");
    other.machines = vec!["Other router".into()];
    server.record_cam(&other, Some(b"G0 X0")).unwrap();
    let records = bodies(&cam, "POST /nc-programs");
    assert!(records[1]["machine_id"].is_null());
    assert!(!fake.seen.lock().unwrap().iter().any(|s| s == "POST /machines"));

    // A record that was not shop-checked sends no check.
    let mut unchecked = posted_program("CAM/Plate/Plate.sbp");
    unchecked.shop_checked = false;
    server.record_cam(&unchecked, Some(b"G0 X0")).unwrap();
    let records = bodies(&cam, "POST /nc-programs");
    assert_eq!(records[2]["checks"], serde_json::json!([]));
    upstream_only(&fake);
}

#[test]
fn a_failed_shop_check_is_sent_as_a_failed_check_and_as_warnings() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let mut record = posted_program("CAM/Plate/Plate.sbp");
    let warnings = vec!["Shop/post.cps: the server can't confirm it is the newest version".to_string(), "Shop/router.mch: the same".to_string()];
    record.warnings = warnings.clone();
    server.record_cam(&record, Some(b"G0 X0")).unwrap();
    let sent = body(&cam, "POST /nc-programs");
    assert_eq!(sent["checks"][0]["passed"], false);
    assert_eq!(sent["checks"][0]["detail"], warnings.join("\n"));
    assert_eq!(sent["warnings"], serde_json::json!(warnings));
    upstream_only(&fake);
}

#[test]
fn a_floor_edit_goes_to_its_program_with_its_details() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let lines = vec![EditLine { at: 1, op: "-".into(), text: "G0 X0".into() }, EditLine { at: 1, op: "+".into(), text: "G0 X1".into() }];
    server.record_cam(&floor_record(Some(lines), Some(AT), "router"), None).unwrap();
    // `connect` reads `/me` first; the record itself sends only the floor edit.
    let seen = fake.seen.lock().unwrap().clone();
    let sent_routes: Vec<String> = seen.into_iter().filter(|s| s != "GET /me" && s != "GET /capabilities").collect();
    assert_eq!(sent_routes, vec![format!("POST /nc-programs/{PROGRAM}/floor-edits")]);
    let sent = body(&cam, &format!("POST /nc-programs/{PROGRAM}/floor-edits"));
    assert_eq!(sent["sha256_before"], sha(b"G0 X0"));
    assert_eq!(sent["sha256_after"], sha(b"G0 X1"));
    assert_eq!(sent["size_after"], 5);
    assert_eq!(sent["lines"], serde_json::json!([{ "at": 1, "op": "-", "text": "G0 X0" }, { "at": 1, "op": "+", "text": "G0 X1" }]));
    assert_eq!(sent["lines_added"], 1);
    assert_eq!(sent["lines_removed"], 1);
    assert_eq!(sent["noticed_at"], AT);
    assert_eq!(sent["workstation"], "PE-PC");
    assert_eq!(sent["os_user"], "router");
    assert_eq!(sent["file_name"], "Plate.sbp");
    assert_eq!(sent["file_modified_at"], "2025-12-08T10:00:00Z");

    let no_time = connect(&fake);
    no_time.record_cam(&floor_record(None, None, "router"), None).unwrap();
    let sent = body(&cam, &format!("POST /nc-programs/{PROGRAM}/floor-edits"));
    assert!(sent["file_modified_at"].is_null());
    upstream_only(&fake);
}

#[test]
fn the_program_list_reads_upstream_rows() {
    let cam = Arc::new(Mutex::new(program_cam()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let list = server.cam_programs(None).unwrap();
    let ids: Vec<&str> = list.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec![
        "cccccccc-0000-4000-8000-000000000003",
        "cccccccc-0000-4000-8000-000000000002",
        "cccccccc-0000-4000-8000-000000000001",
    ]);
    let p = &list[0];
    assert_eq!(p.job, JOB);
    assert_eq!(p.program, "Plate.sbp");
    assert_eq!(p.release_state.as_deref(), Some("released"));
    assert_eq!(p.release_at.as_deref(), Some("2026-12-04T10:00:00Z"));
    assert!(p.outdated);
    assert_eq!(p.posted_at, "2026-12-03T10:00:00Z");
    assert_eq!(p.size, 0);
    let p = &list[1];
    assert_eq!(p.job, "nc-program/cccccccc-0000-4000-8000-000000000002");
    assert_eq!(p.program, "cccccccc-0000-4000-8000-000000000002.nc");
    assert_eq!(p.release_state.as_deref(), Some("withdrawn"));
    let p = &list[2];
    assert_eq!(p.job, "nc-program/cccccccc-0000-4000-8000-000000000001");
    assert!(p.release_state.is_none());

    let only = server.cam_programs(Some(JOB)).unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].id, "cccccccc-0000-4000-8000-000000000003");
    upstream_only(&fake);
}

#[test]
fn one_program_comes_from_its_route_or_from_the_list() {
    let with_route = Arc::new(Mutex::new(program_cam()));
    with_route.lock().unwrap().program_route = true;
    let fake = cam_fake(&with_route);
    let server = connect(&fake);
    let p = server.cam_program("cccccccc-0000-4000-8000-000000000003").unwrap();
    assert_eq!(p.job, JOB);
    assert_eq!(p.release_by.as_deref(), Some("PE Two"));
    assert_eq!(p.release_note.as_deref(), Some("again"));
    assert_eq!(p.release_at.as_deref(), Some("2026-12-04T10:00:00Z"));
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.iter().any(|s| s == "GET /nc-programs/cccccccc-0000-4000-8000-000000000003"), "{seen:?}");
    assert!(!seen.iter().any(|s| s == "GET /nc-programs"), "{seen:?}");
    assert!(matches!(server.cam_program("cccccccc-0000-4000-8000-000000000099"), Err(ServerError::NotFound(_))));
    assert_eq!(server.cam_program_file(PROGRAM).unwrap(), b"G0 X0".to_vec());
    assert!(fake.seen.lock().unwrap().iter().any(|s| s == &format!("GET /nc-programs/{PROGRAM}/file")));
    upstream_only(&fake);

    // No program route on this server: the same program comes from the list, and the missing route is remembered.
    let no_route_cam = Arc::new(Mutex::new(program_cam()));
    let fake = cam_fake(&no_route_cam);
    let server = connect(&fake);
    for _ in 0..2 {
        let p = server.cam_program("cccccccc-0000-4000-8000-000000000003").unwrap();
        assert_eq!(p.job, JOB);
        assert_eq!(p.release_by.as_deref(), Some("PE Two"));
        assert_eq!(p.release_note.as_deref(), Some("again"));
        assert_eq!(p.release_at.as_deref(), Some("2026-12-04T10:00:00Z"));
    }
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, "GET /nc-programs/cccccccc-0000-4000-8000-000000000003"), 1, "{seen:?}");
    assert!(matches!(server.cam_program("cccccccc-0000-4000-8000-000000000099"), Err(ServerError::NotFound(_))));
    upstream_only(&fake);
}

#[test]
fn cam_fields_are_cut_to_upstreams_limits() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);

    let mut record = posted_program(&format!("CAM/Plate/{}.sbp", "é".repeat(300)));
    let mut warnings = vec!["x".repeat(3000), "   ".to_string()];
    warnings.extend((2..70).map(|n| format!("w{n}")));
    record.warnings = warnings;
    record.at = 5;
    server.record_cam(&record, Some(b"G0 X0")).unwrap();
    let sent = body(&cam, "POST /nc-programs");
    let sent_warnings = sent["warnings"].as_array().unwrap();
    assert_eq!(sent_warnings.len(), 64);
    assert_eq!(sent_warnings[0].as_str().unwrap().chars().count(), 2000);
    assert!(sent_warnings.iter().all(|w| !w.as_str().unwrap().is_empty()));
    assert_eq!(sent_warnings[63], "6 more warnings were not sent");
    let file_name = sent["file_name"].as_str().unwrap();
    assert_eq!(file_name.chars().count(), 255);
    assert!(!file_name.contains('/'));

    let mut built_at_five = built();
    built_at_five.at = 5;
    server.record_cam(&built_at_five, None).unwrap();
    let event = event_bodies(&cam).pop().unwrap();
    assert!(event["happened_at"].as_u64().unwrap() >= 1_577_836_800);

    let long_line = format!("G0\u{1}{}", "y".repeat(2100));
    let long_user = "r".repeat(300);
    let lines = vec![EditLine { at: 1, op: "+".into(), text: long_line }];
    server.record_cam(&floor_record(Some(lines), Some(AT), &long_user), None).unwrap();
    let edit = body(&cam, &format!("POST /nc-programs/{PROGRAM}/floor-edits"));
    let text = edit["lines"][0]["text"].as_str().unwrap();
    assert_eq!(text.chars().count(), 2000);
    assert!(!text.contains('\u{1}'));
    assert_eq!(edit["os_user"].as_str().unwrap().chars().count(), 200);
    upstream_only(&fake);
}

#[test]
fn a_server_error_waits_and_a_validation_error_refuses() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    cam.lock().unwrap().event_answer = Some(json(500, serde_json::json!({ "error": { "code": "internal", "reason": null, "message": "internal error: boom" } })));
    assert!(matches!(server.record_cam(&built(), None), Err(ServerError::Unavailable(_))));
    cam.lock().unwrap().event_answer = Some(json(422, serde_json::json!({ "error": { "code": "validation", "reason": null, "message": "validation error: the event must be built or refreshed" } })));
    assert!(matches!(server.record_cam(&built(), None), Err(ServerError::Other(_))));
    cam.lock().unwrap().event_answer = Some(json(429, serde_json::json!({ "error": { "code": "too_many", "reason": null, "message": "slow down" } })));
    assert!(matches!(server.record_cam(&built(), None), Err(ServerError::Unavailable(_))));
    upstream_only(&fake);
}

#[test]
fn a_missing_route_waits_and_a_json_404_refuses() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    cam.lock().unwrap().floor_answer = Some(no_route());
    assert!(matches!(server.record_cam(&floor_record(None, None, "router"), None), Err(ServerError::NoRoute(_))));
    cam.lock().unwrap().floor_answer = Some(json(404, serde_json::json!({ "error": { "code": "not_found", "reason": null, "message": "not found: NC program" } })));
    assert!(matches!(server.record_cam(&floor_record(None, None, "router"), None), Err(ServerError::NotFound(_))));
    upstream_only(&fake);
}

#[test]
fn a_record_with_no_piece_is_refused_before_anything_is_sent() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let before = fake.seen.lock().unwrap().len();
    let mut record = built();
    record.piece = None;
    match server.record_cam(&record, None) {
        Err(ServerError::Other(m)) => assert!(m.contains("no checked-in item"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(post_order(&cam).is_empty());
    assert_eq!(fake.seen.lock().unwrap().len(), before);
    upstream_only(&fake);
}

#[test]
fn a_project_is_found_by_its_name_and_its_setups_item() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    {
        let mut c = cam.lock().unwrap();
        c.setups = vec![
            serde_json::json!({ "id": "dddddddd-0000-4000-8000-000000000002", "item_id": POST_ITEM, "name": JOB, "created_at": "2026-12-02T10:00:00Z" }),
            serde_json::json!({ "id": "dddddddd-0000-4000-8000-000000000001", "item_id": ITEM, "name": JOB, "created_at": "2026-12-01T10:00:00Z" }),
        ];
        c.projects = vec![
            serde_json::json!({ "id": "eeeeeeee-0000-4000-8000-000000000002", "mfg_setup_id": "dddddddd-0000-4000-8000-000000000002", "name": JOB, "created_at": "2026-12-02T10:00:00Z" }),
            serde_json::json!({ "id": "eeeeeeee-0000-4000-8000-000000000001", "mfg_setup_id": "dddddddd-0000-4000-8000-000000000001", "name": JOB, "created_at": "2026-12-01T10:00:00Z" }),
        ];
    }
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    server.record_cam(&built(), None).unwrap();
    assert_eq!(post_order(&cam), vec!["POST /cam-projects/eeeeeeee-0000-4000-8000-000000000001/events"]);
    upstream_only(&fake);

    // A project of this name whose setup is of another item is not used.
    let other = Arc::new(Mutex::new(Cam::default()));
    {
        let mut c = other.lock().unwrap();
        c.setups = vec![serde_json::json!({ "id": "dddddddd-0000-4000-8000-000000000002", "item_id": POST_ITEM, "name": JOB, "created_at": "2026-12-02T10:00:00Z" })];
        c.projects = vec![serde_json::json!({ "id": "eeeeeeee-0000-4000-8000-000000000002", "mfg_setup_id": "dddddddd-0000-4000-8000-000000000002", "name": JOB, "created_at": "2026-12-02T10:00:00Z" })];
    }
    let fake = cam_fake(&other);
    let server = connect(&fake);
    server.record_cam(&built(), None).unwrap();
    assert_eq!(post_order(&other), vec!["POST /mfg-setups", "POST /cam-projects", "POST /cam-projects/bbbbbbbb-0000-4000-8000-000000000002/events"]);
    assert_eq!(body(&other, "POST /mfg-setups")["item_id"], ITEM);
    upstream_only(&fake);
}

#[test]
fn a_missing_input_version_gives_a_warning_and_a_repeat_is_left_out() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    let mut record = built();
    record.posts = vec![
        CamFileRef { item: POST_ITEM.into(), number: 2, sha256: sha(b"post2") },
        CamFileRef { item: POST_ITEM.into(), number: 1, sha256: sha(b"post") },
        CamFileRef { item: POST_ITEM.into(), number: 1, sha256: sha(b"post") },
    ];
    server.record_cam(&record, None).unwrap();
    let event = event_bodies(&cam).pop().unwrap();
    assert_eq!(
        event["inputs"],
        serde_json::json!([
            { "role": "post", "item_id": POST_ITEM, "file_version_id": POST_V, "sha256": sha(b"post") },
            { "role": "template", "item_id": TPL_ITEM, "file_version_id": TPL_V, "sha256": sha(b"template") }
        ])
    );
    assert_eq!(event["warnings"], serde_json::json!([format!("{POST_ITEM} version 2 is not on the server")]));
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(count(&seen, &format!("GET /items/{POST_ITEM}/versions")), 1, "{seen:?}");
    upstream_only(&fake);
}

// ---- The model split (`pdm_agent_solidcraft::split::flow`) against the HTTP server ----

/// The part item that the split adds, and its one version.
const SPLIT_PART: &str = "dddddddd-0000-4000-8000-000000000001";
const SPLIT_PART_V: &str = "dddddddd-aaaa-4000-8000-000000000001";

/// What the split fake saw: each check-in body, and each property PUT as (path, body).
#[derive(Default)]
struct SplitLog {
    checkins: Vec<serde_json::Value>,
    puts: Vec<(String, serde_json::Value)>,
}

/// A version of the fake with no links to read (`reference_items` 0).
fn no_links(mut version: serde_json::Value) -> serde_json::Value {
    version["reference_items"] = serde_json::json!(0);
    version
}

/// The part item as upstream answers it once `bytes` are its version.
fn part_item(bytes: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "item": { "id": SPLIT_PART, "owner_id": ME, "name": "Shelf.dxf" },
        "file": { "id": FILE_ID, "item_id": SPLIT_PART, "filename": "Shelf.dxf", "mime_type": "application/octet-stream", "created_at": "2026-12-08T11:00:00Z" },
        "lock": null,
        "versions": [no_links(detail(SPLIT_PART_V, 1, bytes))],
        "head_version": no_links(detail(SPLIT_PART_V, 1, bytes)),
        "path": "Job/Parts/part/Shelf.dxf",
        "lease": null
    })
}

/// An upstream server with the design `Job/part.sc` (item `ITEM`, newest version `V2`, bytes
/// `two`) and no part yet. A split adds `Job/Parts/part/Shelf.dxf` as `SPLIT_PART`. The fake keeps
/// each check-in body and each property PUT. `features` as in `reference_fake`.
fn split_fake(features: Option<&'static [&'static str]>) -> (Fake, Arc<Mutex<SplitLog>>) {
    let log = Arc::new(Mutex::new(SplitLog::default()));
    let kept = Arc::clone(&log);
    let stored: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let part_bytes = Arc::clone(&stored);
    let design = no_links(detail(V2, 2, b"two"));
    let design_item = serde_json::json!({
        "item": { "id": ITEM, "owner_id": ME, "name": "part.sc" },
        "file": { "id": FILE_ID, "item_id": ITEM, "filename": "part.sc", "mime_type": "application/octet-stream", "created_at": "2026-12-08T09:00:00Z" },
        "lock": null,
        "versions": [design.clone()],
        "head_version": design.clone(),
        "path": "Job/part.sc",
        "lease": null
    });
    let fake = serve(Arc::new(move |method, p, body| match (method, p) {
        (_, "/me") => me(),
        ("GET", "/capabilities") => match features {
            Some(f) => json(200, serde_json::json!({ "api": 1, "version": "0.1.0", "features": f })),
            None => no_route(),
        },
        ("GET", p) if p.starts_with("/items/by-path?path=Job/part.sc") => json(200, design_item.clone()),
        ("GET", p) if p == format!("/versions/{V2}/blob") => (200, vec![("content-digest".into(), format!("sha-256={}", sha(b"two")))], b"two".to_vec()),
        ("GET", p) if p.starts_with("/items/by-path?path=Job/Parts/part/Shelf.dxf") => {
            json(404, serde_json::json!({ "error": { "reason": "no_item", "message": "no item at that path" } }))
        }
        ("POST", "/items/by-path") => json(200, serde_json::json!({ "item": { "id": SPLIT_PART } })),
        ("POST", p) if p == format!("/items/{SPLIT_PART}/checkout") => json(200, serde_json::json!({ "lock": { "acquired_at": "2026-12-08T10:00:00Z" } })),
        ("PUT", "/blobs") => {
            *part_bytes.lock().unwrap() = body.to_vec();
            json(200, serde_json::json!({ "blob": { "sha256": sha(body) } }))
        }
        ("POST", p) if p == format!("/items/{SPLIT_PART}/checkin") => {
            kept.lock().unwrap().checkins.push(serde_json::from_slice(body).unwrap());
            json(200, serde_json::json!({ "version": { "id": SPLIT_PART_V, "file_id": FILE_ID, "seq": 1, "committed_at": "2026-12-08T11:00:00Z" } }))
        }
        ("GET", p) if p == format!("/items/{SPLIT_PART}") => {
            let bytes = part_bytes.lock().unwrap().clone();
            json(200, part_item(&bytes))
        }
        ("GET", p) if p == format!("/items/{SPLIT_PART}/properties") => json(200, serde_json::json!({ "properties": [] })),
        ("PUT", p) if p.starts_with(&format!("/items/{SPLIT_PART}/properties/")) => {
            kept.lock().unwrap().puts.push((p.to_string(), serde_json::from_slice(body).unwrap()));
            json(200, serde_json::json!({ "property": {} }))
        }
        ("GET", p) if p.starts_with("/items/paths") => {
            let bytes = part_bytes.lock().unwrap().clone();
            json(200, serde_json::json!({ "items": [
                { "item_id": ITEM, "path": "Job/part.sc", "head": design.clone(), "lock": null },
                { "item_id": SPLIT_PART, "path": "Job/Parts/part/Shelf.dxf", "head": no_links(detail(SPLIT_PART_V, 1, &bytes)), "lock": null }
            ], "total": 2 }))
        }
        _ => no_route(),
    }));
    (fake, log)
}

const SHELF_FACES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/faces-shelf.json");
const SHELF_FLAT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/flat-shelf.dxf");

/// A stand-in `solidcraft-cli` for a design with one body, "Shelf" (19 mm, its faces from
/// `faces-shelf.json`, its flat `flat-shelf.dxf`).
struct ShelfCli;

impl SplitCli for ShelfCli {
    fn run(&self, _design: &std::path::Path, commands: &[serde_json::Value], _work: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
        match commands[0]["command"].as_str().unwrap_or_default() {
            "inspect.measure" => Ok(vec![serde_json::json!({ "bodies": [{ "name": "Shelf" }] })]),
            "sheet.measure_body" => {
                let text = std::fs::read_to_string(SHELF_FACES).map_err(|e| e.to_string())?;
                let faces: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                Ok(vec![serde_json::json!({ "thickness_mm": 19.0 }), serde_json::json!({ "faces": faces["faces"].clone() })])
            }
            "sheet.recognize" => {
                let dest = commands[2]["params"]["path"].as_str().unwrap_or_default();
                std::fs::copy(SHELF_FLAT, dest).map_err(|e| e.to_string())?;
                Ok(vec![serde_json::json!({}), serde_json::json!({}), serde_json::json!({})])
            }
            other => Err(format!("the stand-in has no answer for {other}")),
        }
    }
}

#[test]
fn a_split_adds_the_part_with_its_properties_and_a_reference_to_the_design() {
    let (fake, log) = split_fake(Some(&["version_references"]));
    let server = connect(&fake);
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), &server, server.holder("PC-A")).unwrap();
    let report = split_design(&mut ws, &ProjectPath::new("Job/part.sc").unwrap(), &ShelfCli).unwrap();

    assert_eq!(report.parts.len(), 1, "{report:?}");
    let part = &report.parts[0];
    assert_eq!(part.state, "added", "{part:?}");
    assert_eq!(part.path, "Job/Parts/part/Shelf.dxf");
    assert_eq!(part.count, 1);

    let log = log.lock().unwrap();
    assert_eq!(log.checkins.len(), 1);
    assert_eq!(log.checkins[0]["references"], serde_json::json!([{ "version_id": V2, "occurrences": 1, "kind": "model" }]), "{}", log.checkins[0]);

    let prefix = format!("/items/{SPLIT_PART}/properties/");
    let mut keys: Vec<&str> = log.puts.iter().filter_map(|(path, _)| path.strip_prefix(prefix.as_str())).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["split.bodies", "split.count", "split.mirror_of", "split.part_key", "split.source_path", "split.source_version", "split.thickness_mm"]
    );
    let value_of = |key: &str| -> serde_json::Value {
        log.puts
            .iter()
            .find(|(path, _)| path.as_str() == format!("{prefix}{key}"))
            .map(|(_, value)| value.clone())
            .unwrap()
    };
    assert_eq!(value_of("split.count"), serde_json::json!({ "value": 1, "value_type": "number" }));
    assert_eq!(value_of("split.source_path"), serde_json::json!({ "value": "Job/part.sc", "value_type": "text" }));
}

#[test]
fn without_version_references_a_split_sends_no_references() {
    let (fake, log) = split_fake(None);
    let server = connect(&fake);
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), &server, server.holder("PC-A")).unwrap();
    let report = split_design(&mut ws, &ProjectPath::new("Job/part.sc").unwrap(), &ShelfCli).unwrap();
    assert_eq!(report.parts.len(), 1, "{report:?}");
    assert_eq!(report.parts[0].state, "added", "{:?}", report.parts[0]);

    let log = log.lock().unwrap();
    assert_eq!(log.checkins.len(), 1);
    assert!(log.checkins[0].get("references").is_none(), "{}", log.checkins[0]);
    assert_eq!(log.puts.len(), 7, "{:?}", log.puts);
}

#[test]
fn an_event_with_another_digest_than_its_version_is_refused() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    let fake = cam_fake(&cam);
    let server = connect(&fake);
    // A STEP copy's digest where the checked-in version's digest belongs.
    let mut record = built();
    record.piece.as_mut().unwrap().sha256 = sha(b"STEP two");
    match server.record_cam(&record, None) {
        Err(ServerError::Other(m)) => assert!(m.contains("not the digest of the version"), "{m}"),
        other => panic!("{other:?}"),
    }
    upstream_only(&fake);
}

#[test]
fn a_step_jobs_records_pass() {
    let cam = Arc::new(Mutex::new(Cam::default()));
    cam.lock().unwrap().machines = vec![serde_json::json!({ "id": MACHINE, "name": "Router 1" })];
    let fake = cam_fake(&cam);
    let server = connect(&fake);

    // The built record of a STEP job: the event sends the version digest and the note.
    let note = pdm_agent_core::cam::step_note("camcraft", "unsupported version");
    let mut step = built();
    step.warnings = vec![note.clone()];
    assert!(!server.record_cam(&step, None).unwrap());
    let event = body(&cam, "POST /cam-projects/bbbbbbbb-0000-4000-8000-000000000002/events");
    assert_eq!(event["file_version_id"], V2);
    assert_eq!(event["sha256"], sha(b"two"));
    assert_eq!(event["warnings"], serde_json::json!([note]));

    // The posted program of the same job: its shop check passes.
    let posted = posted_program("Plate.sbp");
    assert!(posted.warnings.is_empty());
    assert!(posted.shop_checked);
    assert!(!server.record_cam(&posted, Some(b"G0 X0")).unwrap());
    let sent = body(&cam, "POST /nc-programs");
    assert_eq!(sent["checks"].as_array().map(Vec::len), Some(1), "{sent}");
    assert_eq!(sent["checks"][0]["name"], "shop_files");
    assert_eq!(sent["checks"][0]["passed"], true);
    upstream_only(&fake);
}


/// A server that takes an add at `Job/part.sc`. `POST /items/by-path` answers `posted`, and
/// `GET /items/by-path` answers `resumed`. `GET /items/{ITEM}` is upstream's item with the part
/// number `part_number`. The second value keeps each POST body.
fn add_fake(posted: (u16, serde_json::Value), resumed: serde_json::Value, part_number: &'static str) -> (Fake, Arc<Mutex<Vec<serde_json::Value>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    let mut item = upstream_item(Some("Job/part.sc"));
    item["item"]["part_number"] = serde_json::json!(part_number);
    let fake = serve(Arc::new(move |method, p, body| match (method, p) {
        (_, "/me") => me(),
        ("POST", "/items/by-path") => {
            kept.lock().unwrap().push(serde_json::from_slice(body).unwrap());
            json(posted.0, posted.1.clone())
        }
        ("GET", p) if p.starts_with("/items/by-path?path=Job/part.sc") => json(200, resumed.clone()),
        ("GET", p) if p == format!("/items/{ITEM}") => json(200, item.clone()),
        ("POST", p) if p == format!("/items/{ITEM}/checkout") => json(200, serde_json::json!({ "lock": { "acquired_at": "2026-12-08T10:00:00Z" } })),
        ("PUT", "/blobs") => json(200, serde_json::json!({ "blob": { "sha256": sha(b"new") } })),
        ("POST", p) if p == format!("/items/{ITEM}/checkin") => json(
            200,
            serde_json::json!({ "version": { "id": V3, "file_id": FILE_ID, "seq": 3, "committed_at": "2026-12-08T11:00:00Z" } }),
        ),
        _ => no_route(),
    }));
    (fake, bodies)
}

#[test]
fn an_add_sends_its_part_number_and_description() {
    let answer = (200, serde_json::json!({ "item": { "id": ITEM, "part_number": "ACME-7" }, "head_version": null, "path": "Job/part.sc" }));
    let (fake, bodies) = add_fake(answer, serde_json::json!({}), "ACME-7");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let fields = ItemFields { part_number: Some("ACME-7".into()), description: Some("Bracket".into()) };
    let mut firsts = Vec::new();
    let item = server
        .add_numbered(&ProjectPath::new("Job/part.sc").unwrap(), &holder, &Uses::default(), &fields, &mut |number| {
            firsts.push(number.to_string());
            Ok(b"new".to_vec())
        })
        .unwrap();
    assert_eq!(item.id, ITEM);
    assert_eq!(firsts, vec!["ACME-7".to_string()]);
    let sent = bodies.lock().unwrap()[0].clone();
    assert_eq!(sent, serde_json::json!({ "path": "Job/part.sc", "part_number": "ACME-7", "description": "Bracket" }));
}

#[test]
fn an_add_with_no_fields_sends_neither() {
    let (fake, bodies) = add_fake((200, serde_json::json!({ "item": { "id": ITEM } })), serde_json::json!({}), "ACME-8");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    server.add(&ProjectPath::new("Job/part.sc").unwrap(), b"new", &holder, &[]).unwrap();
    let sent = bodies.lock().unwrap()[0].clone();
    assert_eq!(sent, serde_json::json!({ "path": "Job/part.sc" }));
}

#[test]
fn the_server_number_goes_to_first() {
    let answer = (200, serde_json::json!({ "item": { "id": ITEM, "part_number": "BE-000012" }, "head_version": null, "path": "Job/part.sc" }));
    let (fake, bodies) = add_fake(answer, serde_json::json!({}), "BE-000012");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let mut firsts = Vec::new();
    server
        .add_numbered(&ProjectPath::new("Job/part.sc").unwrap(), &holder, &Uses::default(), &ItemFields::default(), &mut |number| {
            firsts.push(number.to_string());
            Ok(b"new".to_vec())
        })
        .unwrap();
    assert_eq!(firsts, vec!["BE-000012".to_string()]);
    assert_eq!(bodies.lock().unwrap()[0], serde_json::json!({ "path": "Job/part.sc" }));
}

#[test]
fn a_resumed_add_reads_the_number_from_the_item() {
    let taken = (409, serde_json::json!({ "error": { "code": "conflict", "reason": "path_taken", "message": "conflict: path taken" } }));
    let resumed = serde_json::json!({ "item": { "id": ITEM, "owner_id": ME }, "head_version": null, "path": "Job/part.sc" });
    let (fake, _) = add_fake(taken, resumed, "BE-000013");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let mut firsts = Vec::new();
    let item = server
        .add_numbered(&ProjectPath::new("Job/part.sc").unwrap(), &holder, &Uses::default(), &ItemFields::default(), &mut |number| {
            firsts.push(number.to_string());
            Ok(b"new".to_vec())
        })
        .unwrap();
    assert_eq!(item.id, ITEM);
    assert_eq!(firsts, vec!["BE-000013".to_string()]);
}

#[test]
fn a_failed_first_sends_nothing_more() {
    let answer = (200, serde_json::json!({ "item": { "id": ITEM, "part_number": "ACME-9" }, "head_version": null, "path": "Job/part.sc" }));
    let (fake, _) = add_fake(answer, serde_json::json!({}), "ACME-9");
    let server = connect(&fake);
    let holder = server.holder("PC-A");
    let err = server
        .add_numbered(&ProjectPath::new("Job/part.sc").unwrap(), &holder, &Uses::default(), &ItemFields::default(), &mut |_| Err("the write failed".into()))
        .err()
        .unwrap();
    assert_eq!(err, ServerError::Other("the write failed".into()));
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.contains(&"POST /items/by-path".to_string()), "{seen:?}");
    assert!(!seen.iter().any(|s| s.contains("/checkout") || s.contains("/blobs") || s.contains("/checkin")), "{seen:?}");
}

#[test]
fn item_fields_and_description() {
    let bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    let mut item = upstream_item(Some("Job/part.sc"));
    item["item"]["part_number"] = serde_json::json!("ACME-7");
    item["item"]["description"] = serde_json::json!("Bracket");
    let fake = serve(Arc::new(move |method, p, body| match (method, p) {
        (_, "/me") => me(),
        ("GET", p) if p == format!("/items/{ITEM}") => json(200, item.clone()),
        ("PUT", p) if p == format!("/items/{ITEM}") => {
            kept.lock().unwrap().push(serde_json::from_slice(body).unwrap());
            json(200, serde_json::json!({ "item": { "id": ITEM } }))
        }
        _ => no_route(),
    }));
    let server = connect(&fake);
    assert_eq!(
        server.item_fields(ITEM).unwrap(),
        ItemFields { part_number: Some("ACME-7".into()), description: Some("Bracket".into()) }
    );
    server.set_description(ITEM, "New").unwrap();
    assert_eq!(bodies.lock().unwrap().clone(), vec![serde_json::json!({ "description": "New" })]);
    assert!(fake.seen.lock().unwrap().contains(&format!("PUT /items/{ITEM}")));
}

/// A server whose part-number list has two pages. Page 1 holds "ACME-10" and "acme-1", and page 2
/// holds `second`. Both pages say `has_more` as the server does.
fn taken_fake(second: &'static str) -> Fake {
    serve(Arc::new(move |_, p, _| match p {
        "/me" => me(),
        "/items?q=ACME-1&include_archived=true&limit=200&page=1" => json(
            200,
            serde_json::json!({ "items": [ { "id": "a", "part_number": "ACME-10" }, { "id": "b", "part_number": "acme-1" } ], "page": 1, "limit": 200, "total": 3, "has_more": true }),
        ),
        "/items?q=ACME-1&include_archived=true&limit=200&page=2" => json(
            200,
            serde_json::json!({ "items": [ { "id": "c", "part_number": second } ], "page": 2, "limit": 200, "total": 3, "has_more": false }),
        ),
        _ => no_route(),
    }))
}

#[test]
fn a_part_number_is_compared_exactly_over_every_page() {
    let fake = taken_fake("ACME-1");
    let server = connect(&fake);
    assert!(server.part_number_taken("ACME-1").unwrap());
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.contains(&"GET /items?q=ACME-1&include_archived=true&limit=200&page=1".to_string()), "{seen:?}");
    assert!(seen.contains(&"GET /items?q=ACME-1&include_archived=true&limit=200&page=2".to_string()), "{seen:?}");

    let fake = taken_fake("ACME-11");
    let server = connect(&fake);
    assert!(!server.part_number_taken("ACME-1").unwrap());
}

/// The item and version ids of a fake store: the prefixes of new ids, and the part `Job/bolt.sc`.
const ITEM_PREFIX: &str = "10000000-0000-4000-8000";
const VERSION_PREFIX: &str = "20000000-0000-4000-8000";
const BOLT_ITEM: &str = "10000000-0000-4000-8000-000000000001";
const BOLT_V: &str = "20000000-0000-4000-8000-000000000001";

/// The versions of an item, oldest first: (version id, bytes).
type StoredVersions = Vec<(String, Vec<u8>)>;

/// A server that keeps items, versions and blobs for a whole flow, and each check-in body with
/// its item id.
struct Store {
    /// Item id -> (project path, versions).
    items: BTreeMap<String, (String, StoredVersions)>,
    blobs: HashMap<String, Vec<u8>>,
    next: u64,
    kept: Vec<(String, serde_json::Value)>,
}

impl Store {
    /// The store with `Job/bolt.sc` in the PDM: one item, one version with the bytes `bolt`.
    fn with_bolt() -> Store {
        let mut items = BTreeMap::new();
        items.insert(BOLT_ITEM.to_string(), ("Job/bolt.sc".to_string(), vec![(BOLT_V.to_string(), b"bolt".to_vec())]));
        Store { items, blobs: HashMap::new(), next: 1, kept: Vec::new() }
    }

    /// A new id with `prefix`: the next number, in the UUID's last group.
    fn new_id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{:012}", self.next)
    }

    /// The version as upstream's version list shows it (no references: `reference_items` is 0).
    fn version_json(id: &str, seq: u64, bytes: &[u8]) -> serde_json::Value {
        let mut v = detail(id, seq, bytes);
        v["reference_items"] = serde_json::json!(0);
        v
    }

    /// The item as `GET /items/{id}` shows it, newest version first.
    fn item_json(id: &str, path: &str, versions: &[(String, Vec<u8>)]) -> serde_json::Value {
        let list: Vec<serde_json::Value> = versions.iter().enumerate().rev().map(|(i, (vid, bytes))| Store::version_json(vid, i as u64 + 1, bytes)).collect();
        let head = list.first().cloned().unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "item": { "id": id, "owner_id": ME, "name": "part.sc" },
            "file": { "id": FILE_ID, "item_id": id, "filename": "part.sc", "mime_type": "application/octet-stream", "created_at": "2026-12-08T09:00:00Z" },
            "lock": null,
            "versions": list,
            "head_version": head,
            "path": path,
            "lease": null
        })
    }
}

/// The answer of the store for one request.
fn store_answer(store: &Mutex<Store>, method: &str, path: &str, body: &[u8]) -> Answer {
    let mut s = store.lock().unwrap();
    if method == "GET" && path.starts_with("/items/by-path?path=") {
        let want = &path["/items/by-path?path=".len()..];
        return match s.items.iter().find(|(_, (p, _))| p.as_str() == want) {
            Some((id, (p, versions))) => json(200, Store::item_json(id, p, versions)),
            None => json(404, serde_json::json!({ "error": { "reason": "no_item", "message": "no such item" } })),
        };
    }
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        (_, ["me"]) => me(),
        ("GET", ["capabilities"]) => json(200, serde_json::json!({ "api": 1, "version": "0.1.0", "features": ["item_paths", "version_references", "unresolved_references"] })),
        ("POST", ["items", "by-path"]) => {
            let v: serde_json::Value = serde_json::from_slice(body).unwrap();
            let want = v["path"].as_str().unwrap().to_string();
            if s.items.values().any(|(p, _)| *p == want) {
                return json(409, serde_json::json!({ "error": { "reason": "path_taken", "message": "taken" } }));
            }
            let id = s.new_id(ITEM_PREFIX);
            s.items.insert(id.clone(), (want, Vec::new()));
            json(200, serde_json::json!({ "item": { "id": id, "part_number": "PN-000002" } }))
        }
        ("GET", ["items", id]) => match s.items.get(*id) {
            Some((p, versions)) => json(200, Store::item_json(id, p, versions)),
            None => no_route(),
        },
        ("GET", ["items", id, "versions"]) => match s.items.get(*id) {
            Some((_, versions)) => {
                let list: Vec<serde_json::Value> = versions.iter().enumerate().rev().map(|(i, (vid, bytes))| Store::version_json(vid, i as u64 + 1, bytes)).collect();
                json(200, serde_json::json!({ "versions": list }))
            }
            None => no_route(),
        },
        ("POST", ["items", _, "checkout"]) => json(200, serde_json::json!({ "lock": { "acquired_at": "2026-12-08T10:00:00Z" } })),
        ("PUT", ["blobs"]) => {
            let digest = sha(body);
            s.blobs.insert(digest.clone(), body.to_vec());
            json(200, serde_json::json!({ "blob": { "sha256": digest } }))
        }
        ("POST", ["items", id, "checkin"]) => {
            let v: serde_json::Value = serde_json::from_slice(body).unwrap();
            s.kept.push((id.to_string(), v.clone()));
            let digest = v["sha256"].as_str().unwrap().to_string();
            let bytes = s.blobs.get(&digest).cloned().unwrap_or_default();
            let vid = s.new_id(VERSION_PREFIX);
            let (_, versions) = s.items.get_mut(*id).unwrap();
            versions.push((vid.clone(), bytes));
            let seq = versions.len() as u64;
            json(200, serde_json::json!({ "version": { "id": vid, "seq": seq, "committed_at": "2026-12-09T10:00:00Z" } }))
        }
        ("GET", ["versions", id, "blob"]) => {
            let bytes = s.items.values().flat_map(|(_, v)| v.iter()).find(|(vid, _)| vid.as_str() == *id).map(|(_, b)| b.clone());
            match bytes {
                Some(bytes) => (200, vec![("content-digest".into(), format!("sha-256={}", sha(&bytes)))], bytes),
                None => no_route(),
            }
        }
        _ => no_route(),
    }
}

#[test]
fn a_design_that_places_a_part_two_times_sends_two_occurrences() {
    let store = Arc::new(Mutex::new(Store::with_bolt()));
    let routes = Arc::clone(&store);
    let fake = serve(Arc::new(move |method, path, body| store_answer(&routes, method, path, body)));
    let server = connect(&fake);
    let root = tempfile::tempdir().unwrap();
    let mut ws = Workspace::open(root.path(), &server, server.holder("PC-A")).unwrap();
    ws.set_design_links(vec![Arc::new(SolidCraftLinks::new(vec!["sc".into()]))]);

    // The part comes to this root first, so the workspace records it.
    ws.check_out(&ProjectPath::new("Job/bolt.sc").unwrap()).unwrap();
    // An assembly that places the part two times with reuse, and a drawing of the part.
    let asm = serde_json::json!({
        "format": "solidcraft/81",
        "links": {"1": {"path": "bolt.sc"}},
        "occurrences": [{"id": 2, "component": 1, "parent": 0}, {"id": 3, "component": 1, "parent": 0}]
    });
    let dwg = serde_json::json!({"format": "solidcraft-drawing/1", "sources": [{"path": "bolt.sc"}]});
    std::fs::write(root.path().join("Job/asm.sc"), asm.to_string()).unwrap();
    std::fs::write(root.path().join("Job/bolt.scdwg"), dwg.to_string()).unwrap();
    ws.add_noting(&ProjectPath::new("Job/asm.sc").unwrap()).unwrap();
    ws.add_noting(&ProjectPath::new("Job/bolt.scdwg").unwrap()).unwrap();

    let kept = store.lock().unwrap().kept.clone();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert_eq!(kept[0].1["references"], serde_json::json!([{ "version_id": BOLT_V, "occurrences": 2, "kind": "model" }]), "{}", kept[0].1);
    assert_eq!(kept[1].1["references"], serde_json::json!([{ "version_id": BOLT_V, "occurrences": 1, "kind": "drawing" }]), "{}", kept[1].1);
}
