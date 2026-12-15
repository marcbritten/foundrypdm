//! End-to-end check of the Onshape router send: a STEP export goes through the
//! whole chain — the Onshape translation (a fake server), the check-in, the
//! SolidCraft conversion, the flat-pattern DXF with its router layers — and a
//! nest accepts the part. A newer Onshape version marks the nest stale.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   The server started with PDM_SOLVECRAFT_CLI pointing at SolidCraft CLI
//!   (or tests/fixtures/fake-solidcraft-cli.sh for a kernel-free run)
//!   and PDM_SPARROW_CLI pointing at a Sparrow executable.
//!
//! Run against a disposable server, never one people use: it creates a user,
//! a project, an item and a nest.

use axum::http::StatusCode as AxumStatusCode;
use axum::{Json, Router, routing::post};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::Mutex;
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

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("router-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-onshape-router" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// Check in a native 80 × 60 × 19 mm SolidCraft sheet-metal panel.
async fn check_in_solidcraft_panel(c: &Client, token: &str, item: &str) {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let design = include_bytes!("fixtures/router-solidcraft-panel.sc");
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(design.as_slice())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "upload: {}", r.status());
    let blob: Value = r.json().await.expect("blob");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}.sc"),
        })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
}

/// The fake Onshape: one part, a STEP translation that is done at once, and
/// the exported file. The translation request bodies are recorded for the test.
async fn fake_onshape() -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
    let step = include_bytes!("fixtures/onshape-router-panel.step").as_slice();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let app = Router::new().route(
        "/api/partstudios/d/{doc}/w/{ws}/e/{eid}/translations",
        post({
            let seen = seen.clone();
            move |body: Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body.0.clone());
                    (
                        AxumStatusCode::ACCEPTED,
                        Json(json!({
                            "id": "t1",
                            "requestState": "DONE",
                            "resultExternalDataIds": ["f1"]
                        })),
                    )
                }
            }
        }),
    );
    // The download route is registered after the parameterised one so the two
    // do not compete: axum matches the most specific path.
    let app = app.route(
        "/api/documents/d/{doc}/externaldata/{fid}",
        axum::routing::get(move || async move { (AxumStatusCode::OK, step) }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake Onshape");
    let address = listener.local_addr().expect("fake Onshape address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("fake Onshape server");
    });
    (format!("http://{address}"), server, seen)
}

/// Poll the item's flat-pattern download until it appears (the conversion and
/// the flat-pattern jobs run in the server's worker). On timeout, the failure
/// names the background jobs so a broken chain is visible.
async fn wait_flat_pattern(c: &Client, token: &str, item: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let r = c
            .get(format!("{}/items/{item}/flat-pattern", base()))
            .bearer_auth(token)
            .send()
            .await
            .expect("flat-pattern request");
        if r.status().is_success() {
            return r.text().await.expect("flat pattern text");
        }
        if tokio::time::Instant::now() >= deadline {
            let (s, v) = send(c, Method::GET, "/jobs?limit=50", &admin_token(), None).await;
            let jobs = if s.is_success() {
                v["jobs"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .filter(|j| {
                                matches!(
                                    j["kind"].as_str(),
                                    Some("cad.solidcraft" | "sheet.flat-pattern")
                                )
                            })
                            .map(|j| {
                                format!(
                                    "{} {}: {}",
                                    j["kind"].as_str().unwrap_or("?"),
                                    j["status"].as_str().unwrap_or("?"),
                                    j["last_error"].as_str().unwrap_or("")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_else(|| format!("job list unreadable ({s})"))
            } else {
                format!("job list refused ({s})")
            };
            panic!("the flat pattern never arrived; background jobs: {jobs}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn check_router_sheet(c: &Client, token: &str, nest_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        let (status, body) = send(
            c,
            Method::GET,
            &format!("/laser-nests/{nest_id}"),
            token,
            None,
        )
        .await;
        assert!(status.is_success(), "nest detail: {status} {body}");
        let nest = &body["detail"]["nest"];
        match nest["status"].as_str() {
            Some("completed") => break,
            Some("failed" | "cancelled") => panic!("nest did not complete: {nest}"),
            _ => assert!(
                tokio::time::Instant::now() < deadline,
                "nest timed out: {nest}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let response = c
        .get(format!("{}/laser-nests/{nest_id}/sheets/0/dxf", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("sheet DXF request");
    assert!(
        response.status().is_success(),
        "sheet DXF: {}",
        response.status()
    );
    let dxf = response.text().await.expect("sheet DXF text");
    for layer in ["OUTLINE", "THROUGH", "DEPTH_6.35"] {
        assert!(
            dxf.lines().any(|line| line.trim() == layer),
            "sheet missing {layer}"
        );
    }
}

#[tokio::test]
#[ignore]
async fn e2e_onshape_router_send_reaches_a_nest() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let (onshape_base, onshape_server, seen) = fake_onshape().await;

    // The org points at the fake Onshape.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/onshape",
        &admin_token(),
        Some(json!({
            "base_url": onshape_base,
            "access_key": "e2e-key",
            "secret": "e2e-secret"
        })),
    )
    .await;
    assert!(s.is_success(), "set Onshape settings: {s} {v}");

    let ed = user_with_role(&c, &key, "editor").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("router-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();

    // Unique Onshape ids per run: a send finds the item already tied to its
    // document element, so reusing ids would pile versions onto an older run's
    // item and its flat patterns.
    let onshape_ids = || uuid::Uuid::new_v4().to_string().replace('-', "");
    let (doc_id, ws_id, el_id) = (onshape_ids(), onshape_ids(), onshape_ids());

    // The router send: a STEP export flagged as a router part.
    let send_body = json!({
        "document_id": doc_id,
        "workspace_id": ws_id,
        "element_id": el_id,
        "project_id": project,
        "format": "STL",
        "router": true
    });
    let (s, v) = send(
        &c,
        Method::POST,
        "/integrations/onshape/send",
        &ed,
        Some(send_body),
    )
    .await;
    assert!(s.is_success(), "router send: {s} {v}");
    assert_eq!(
        v["flat_pattern_queued"],
        json!(true),
        "the send should queue the flat pattern chain"
    );
    let item = v["item_id"].as_str().expect("item id").to_string();

    // The translation asked for the STEP of the element.
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "one translation request: {seen:?}");
    assert_eq!(seen[0]["formatName"], json!("STEP"));
    assert_eq!(seen[0]["storeInDocument"], json!(false));

    // The chain finishes: a flat-pattern DXF with the router layers.
    let dxf = wait_flat_pattern(&c, &ed, &item).await;
    assert!(dxf.contains("OUTLINE"), "the outline layer: {dxf}");
    assert!(
        dxf.contains("THROUGH"),
        "the cut-outs became THROUGH: {dxf}"
    );
    assert!(
        dxf.contains("DEPTH_6.35"),
        "the 19 − 12.65 pocket became DEPTH_6.35: {dxf}"
    );
    assert!(
        !dxf.contains("POCKET_"),
        "no SolidCraft layer survives: {dxf}"
    );

    // Manual regeneration goes through a job without the send's router flag.
    let (status, body) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/flat-pattern/generate"),
        &ed,
        None,
    )
    .await;
    assert!(status.is_success(), "queue regeneration: {status} {body}");
    let regeneration = body["job"]["id"].as_str().expect("regeneration job");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let (status, body) =
            send(&c, Method::GET, &format!("/jobs/{regeneration}"), &ed, None).await;
        assert!(status.is_success(), "regeneration job: {status} {body}");
        match body["job"]["status"].as_str() {
            Some("done") => break,
            Some("failed" | "cancelled") => panic!("regeneration failed: {body}"),
            _ => assert!(
                tokio::time::Instant::now() < deadline,
                "regeneration timed out: {body}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // The regenerated DXF still uses router layers.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/flat-pattern/layers"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "flat-pattern layers: {s} {v}");
    let layers: Vec<String> = v["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .map(|l| l["layer"].as_str().unwrap_or_default().to_string())
        .collect();
    for want in ["OUTLINE", "THROUGH", "DEPTH_6.35"] {
        assert!(
            layers.iter().any(|l| l == want),
            "layer {want} missing from {layers:?}"
        );
    }

    // A nest accepts the part: the preflight resolves it, the run is created.
    let nest_body = json!({
        "name": format!("router-nest-{key}"),
        "parts": [{ "item_id": item, "quantity": 1 }],
        "stock_width_mm": 500.0,
        "stock_height_mm": 500.0
    });
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests/validate",
        &ed,
        Some(nest_body.clone()),
    )
    .await;
    assert!(s.is_success(), "validate nest: {s}");
    assert_eq!(v["ok"], json!(true), "the nest should accept the part: {v}");
    assert_eq!(v["parts"][0]["unit"], json!("mm"));

    let (s, v) = send(&c, Method::POST, "/laser-nests", &ed, Some(nest_body)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "create nest: {s} {v}");
    let nest_id = v["nest"]["id"].as_str().expect("nest id").to_string();

    // A mixed nest (the Onshape part beside a SolidCraft-style part) builds
    // too: the preflight reports the material/thickness mix, and with the
    // confirmation the run is created with both parts resolved.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &ed,
        Some(json!({ "description": format!("mixed nest {key}") })),
    )
    .await;
    assert!(s.is_success(), "create second item: {s} {v}");
    let solidcraft_item = v["item"]["id"].as_str().expect("item").to_string();
    check_in_solidcraft_panel(&c, &ed, &solidcraft_item).await;
    let (status, body) = send(
        &c,
        Method::POST,
        &format!("/items/{solidcraft_item}/flat-pattern/generate"),
        &ed,
        None,
    )
    .await;
    assert!(
        status.is_success(),
        "queue SolidCraft panel DXF: {status} {body}"
    );
    wait_flat_pattern(&c, &ed, &solidcraft_item).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{solidcraft_item}/sheet-metal"),
        &ed,
        Some(json!({ "material": "Mild steel A36", "thickness_mm": 19.0 })),
    )
    .await;
    assert!(s.is_success(), "sheet-metal spec: {s} {v}");

    let mixed_body = json!({
        "name": format!("mixed-nest-{key}"),
        "parts": [
            { "item_id": item, "quantity": 1 },
            { "item_id": solidcraft_item, "quantity": 1 }
        ],
        "stock_width_mm": 500.0,
        "stock_height_mm": 500.0
    });
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests/validate",
        &ed,
        Some(mixed_body.clone()),
    )
    .await;
    assert!(s.is_success(), "validate mixed nest: {s}");
    assert_eq!(v["ok"], json!(false), "the mix is reported: {v}");
    assert_eq!(v["mixed_material"], json!(true));
    assert_eq!(v["problems"], json!([]), "both parts resolve: {v}");

    let mut confirmed = mixed_body.clone();
    confirmed["mixed_ok"] = json!(true);
    let (s, v) = send(&c, Method::POST, "/laser-nests", &ed, Some(confirmed)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "create mixed nest: {s} {v}");
    let mixed_nest_id = v["nest"]["id"].as_str().expect("nest id").to_string();
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/laser-nests/{mixed_nest_id}"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "mixed nest detail: {s}");
    assert_eq!(
        v["detail"]["parts"].as_array().map(|p| p.len()),
        Some(2),
        "the mixed nest holds both parts: {v}"
    );

    check_router_sheet(&c, &ed, &mixed_nest_id).await;

    // A newer Onshape version marks the nest stale: the new geometry supersedes
    // the version the nest pinned.
    let (s, v) = send(
        &c,
        Method::POST,
        "/integrations/onshape/send",
        &ed,
        Some(json!({
            "document_id": doc_id,
            "workspace_id": ws_id,
            "element_id": el_id,
            "project_id": project,
            "format": "STL",
            "router": false
        })),
    )
    .await;
    assert!(s.is_success(), "re-send: {s} {v}");
    assert_eq!(v["flat_pattern_queued"], json!(true));
    assert_eq!(v["version"]["native_format"], "step");
    assert_eq!(v["item_id"], item);
    assert!(v["version"]["commit_message"].as_str().is_some_and(
        |message| message.contains(&doc_id) && message.contains(&ws_id) && message.contains(&el_id)
    ));
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/where-used"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "where-used: {s}");
    let nests = v["where_used"]["nests"].as_array().expect("nests");
    let nest = nests
        .iter()
        .find(|n| n["id"].as_str() == Some(nest_id.as_str()))
        .expect("the nest in the item's where-used");
    assert_eq!(
        nest["stale"],
        json!(true),
        "the new Onshape version should mark the nest stale: {nest}"
    );

    onshape_server.abort();
}
