//! End-to-end check of generated output provenance and staleness (issue #86):
//! the item's outputs record the exact source version and inputs each
//! generated file came from; an output goes stale when a newer version is
//! checked in; a release pins the outputs of its version; regenerating
//! appends a new output and leaves the pinned one untouched; a blob changed
//! outside the PDM is detected and refused instead of served as verified,
//! and regenerating repairs it; a recorded output whose stored file is gone
//! answers 404 instead of a storage error.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   The server started with PDM_SOLVECRAFT_CLI pointing at
//!   tests/fixtures/fake-outputs-cli.sh (the fake CLI writes flat-pattern DXF
//!   and STEP without a CAD kernel; see the fixture's header).
//!   For the tamper check: PDM_E2E_STORAGE_DIR = the server's
//!   PDM_STORAGE_LOCAL directory. The test corrupts one blob file there and
//!   restores it; without the variable the tamper check is skipped.
//!
//! Run against a disposable server, never one people use: it creates users, a
//! project, two items and jobs. Like e2e_release_snapshot it turns the org's
//! release-approval gate off so the release is direct.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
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
        Some(json!({ "email": format!("outputs-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-item-outputs" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

async fn new_project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("outputs-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    v["project"]["id"].as_str().expect("project").to_string()
}

/// Check in `bytes` as a new head version of `item` under `filename`. The
/// check-in builds on the version the item shows now (its head seq), as the
/// portal does; a first check-in supplies no base.
async fn checkin(c: &Client, token: &str, item: &str, bytes: &[u8], filename: &str) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let (_, d) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    let base_seq = d["head_version"]["seq"].as_i64();
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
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
            "filename": filename,
            "base_version": base_seq,
        })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
}

/// Poll a job until it settles; returns the job object.
async fn wait_job(c: &Client, token: &str, job_id: &str) -> Value {
    for _ in 0..60 {
        let (s, v) = send(c, Method::GET, &format!("/jobs/{job_id}"), token, None).await;
        assert!(s.is_success(), "job read: {s}");
        let job = v["job"].clone();
        if matches!(
            job["status"].as_str(),
            Some("done") | Some("failed") | Some("dead")
        ) {
            return job;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("job {job_id} did not settle in 60s");
}

/// The item's recorded outputs, newest first (as GET /items/{id}/outputs returns them).
async fn outputs_of(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/outputs"),
        token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "outputs: {v}");
    v["outputs"].as_array().cloned().unwrap_or_default()
}

/// Wait until `outputs_of` has an output matching `pred`, polling the server.
async fn wait_output(c: &Client, token: &str, item: &str, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
    for _ in 0..60 {
        let outs = outputs_of(c, token, item).await;
        if outs.iter().any(&pred) {
            return outs;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("no output matched within 60s for item {item}");
}

#[tokio::test]
#[ignore]
async fn e2e_item_outputs_record_provenance_staleness_and_release_pins() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;
    // The release is direct, not gated on approval (as e2e_release_snapshot does).
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release approval gate");

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &ed,
        Some(json!({ "description": "Outputs plate" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item").to_string();

    // A SolidCraft design checked in as v1, then the flat pattern generated.
    checkin(&c, &ed, &item, b"design v1 plate", "plate.sc").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/flat-pattern/generate"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "generate: {s} {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "generate job: {job}");

    // The recorded output: the exact version, the inputs the generator saw,
    // and a current state.
    let outs = outputs_of(&c, &ed, &item).await;
    assert_eq!(outs.len(), 1, "one output after generate: {outs:?}");
    let o = &outs[0];
    assert_eq!(o["kind"], "flat_pattern_dxf");
    assert_eq!(o["origin"], "generated");
    assert_eq!(o["state"], "current", "{o}");
    assert_eq!(o["source_version_seq"], 1, "{o}");
    assert!(
        o["generator"].as_str().unwrap_or("").contains("sheet.export_dxf"),
        "{o}"
    );
    assert_eq!(o["inputs"]["router_layers"], false, "{o}");
    assert_eq!(o["inputs"]["design_source"], "native", "{o}");
    assert!(o["inputs"]["design_sha256"].is_string(), "{o}");
    assert_eq!(o["in_use"], true, "the generated pattern is the item's flat pattern");
    assert!(o["pinned_release"].is_null(), "{o}");
    let id1 = o["id"].as_str().expect("output id").to_string();
    let sha1 = o["sha256"].as_str().expect("sha").to_string();

    // Releasing v1 pins its output: the row keeps the release's label.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "release: {s} {v}");
    let label = v["revision"]["label"].as_str().expect("label").to_string();
    assert_eq!(label, "A");
    let outs = outputs_of(&c, &ed, &item).await;
    assert_eq!(outs.len(), 1);
    assert_eq!(outs[0]["pinned_release"], "A", "{outs:?}");
    assert_eq!(outs[0]["state"], "current");

    // A newer version is checked in: the output goes stale, the pin stays.
    checkin(&c, &ed, &item, b"design v2 plate, longer", "plate.sc").await;
    let outs = outputs_of(&c, &ed, &item).await;
    assert_eq!(outs.len(), 1, "still one output: {outs:?}");
    assert_eq!(outs[0]["state"], "stale", "{outs:?}");
    let reason = outs[0]["state_reason"].as_str().unwrap_or("");
    assert!(reason.contains("v1") && reason.contains("head"), "reason: {reason}");
    assert_eq!(outs[0]["pinned_release"], "A", "the release pin survives staleness");

    // Regenerate: a new output for v2 is appended. The one pinned to release
    // A is untouched — same row, same bytes, same label.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "flat_pattern_dxf" })),
    )
    .await;
    assert!(s.is_success(), "regenerate: {s} {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "regenerate job: {job}");
    let outs = outputs_of(&c, &ed, &item).await;
    assert_eq!(outs.len(), 2, "regeneration appends: {outs:?}");
    let cur = outs
        .iter()
        .find(|o| o["source_version_seq"] == 2)
        .expect("a v2 output");
    assert_eq!(cur["state"], "current", "{cur}");
    assert_eq!(cur["in_use"], true, "the new pattern is the item's flat pattern now");
    assert_ne!(cur["sha256"], sha1, "the new design flattens differently");
    let old = outs.iter().find(|o| o["id"] == id1).expect("the v1 output");
    assert_eq!(old["sha256"], sha1, "the pinned output kept its bytes");
    assert_eq!(old["pinned_release"], "A");
    assert_eq!(old["state"], "stale");
    assert_eq!(old["in_use"], false, "the superseded pattern is no longer the item's");

    // The pinned output still downloads, with its recorded digest.
    let r = c
        .get(format!("{}/items/{item}/outputs/{id1}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "download the pinned output");
    let digest = r
        .headers()
        .get("content-digest")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(digest.contains(&sha1), "digest header: {digest}");
    let body = r.bytes().await.expect("body");
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("ENDSEC"), "a DXF came back: {text}");
}

#[tokio::test]
#[ignore]
async fn e2e_item_outputs_step_tamper_and_roles() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let viewer = user_with_role(&c, &key, "viewer").await;
    let project = new_project(&c, &ed, &key).await;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &ed,
        Some(json!({ "description": "Outputs block" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item").to_string();

    // A convertible CAD file: checking it in converts it to STEP automatically,
    // and the conversion lands in the outputs with its provenance.
    checkin(&c, &ed, &item, b"step block v1", "block.step").await;
    let outs = wait_output(&c, &ed, &item, |o| o["kind"] == "step").await;
    let st = outs
        .iter()
        .find(|o| o["kind"] == "step")
        .expect("a step output")
        .clone();
    assert_eq!(st["origin"], "generated");
    assert_eq!(st["state"], "current", "{st}");
    assert_eq!(st["source_version_seq"], 1, "{st}");
    assert!(
        st["generator"].as_str().unwrap_or("").contains("convert"),
        "{st}"
    );

    // Regenerate appends another recorded conversion of the same version.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "step" })),
    )
    .await;
    assert!(s.is_success(), "regenerate step: {s} {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "regenerate job: {job}");
    let outs = outputs_of(&c, &ed, &item).await;
    let steps: Vec<_> = outs.iter().filter(|o| o["kind"] == "step").collect();
    assert_eq!(steps.len(), 2, "regeneration appended a step: {outs:?}");
    assert!(steps.iter().all(|o| o["state"] == "current"));

    // A newer version: the old conversion goes stale, the automatic one for
    // the new version is current.
    checkin(&c, &ed, &item, b"step block v2, longer", "block.step").await;
    let outs = wait_output(&c, &ed, &item, |o| {
        o["kind"] == "step" && o["source_version_seq"] == 2 && o["state"] == "current"
    })
    .await;
    let v1 = outs
        .iter()
        .find(|o| o["kind"] == "step" && o["source_version_seq"] == 1)
        .expect("the v1 step");
    assert_eq!(v1["state"], "stale", "{v1}");

    // Roles and refusals: a viewer reads but does not regenerate; the kinds
    // without a generator are refused with a clear message.
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/outputs"),
        &viewer,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "a viewer reads the outputs");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &viewer,
        Some(json!({ "kind": "step" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer does not regenerate: {v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "pdf" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "pdf: {v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("PDF generator"),
        "{v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "bogus" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "bogus kind: {v}");

    // Tamper detection: corrupt the stored blob of the current STEP and the
    // output is no longer served as the verified generated file. Needs the
    // server's local storage directory (PDM_E2E_STORAGE_DIR).
    let Ok(dir) = std::env::var("PDM_E2E_STORAGE_DIR") else {
        eprintln!("PDM_E2E_STORAGE_DIR not set; skipping the tamper check");
        return;
    };
    let cur = outputs_of(&c, &ed, &item)
        .await
        .into_iter()
        .find(|o| o["kind"] == "step" && o["state"] == "current")
        .expect("a current step");
    let cur_sha = cur["sha256"].as_str().expect("sha").to_string();
    let cur_id = cur["id"].as_str().expect("id").to_string();
    let blob_path = std::path::Path::new(&dir).join(&cur_sha);
    let original = std::fs::read(&blob_path)
        .unwrap_or_else(|e| panic!("read the blob {}: {e}", blob_path.display()));
    std::fs::write(&blob_path, b"corrupted by hand")
        .unwrap_or_else(|e| panic!("corrupt the blob: {e}"));

    let outs = outputs_of(&c, &ed, &item).await;
    let t = outs
        .iter()
        .find(|o| o["id"] == cur_id)
        .expect("the tampered output");
    assert_eq!(t["state"], "tampered", "{t}");
    let r = c
        .get(format!("{}/items/{item}/outputs/{cur_id}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::CONFLICT, "tampered download refused");
    let body: Value = r.json().await.unwrap_or(Value::Null);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("modified outside the PDM"),
        "{body}"
    );

    // Regeneration repairs a tampered output: the generator is deterministic,
    // so the fresh bytes hash to the same key — and the route drops the
    // corrupted blob first, so the regeneration's write is not deduplicated
    // away by the corrupted file that is already there (the bug this test
    // pins down: a new row used to point at the same corrupted file).
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "step" })),
    )
    .await;
    assert!(s.is_success(), "regenerate after the tamper: {s} {v}");
    let repaired: Vec<String> = v["repaired"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    assert!(repaired.contains(&cur_id), "the tampered output is repaired: {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "regenerate job: {job}");
    let outs = outputs_of(&c, &ed, &item).await;
    let back = outs.iter().find(|o| o["id"] == cur_id).expect("the output");
    assert_eq!(back["state"], "current", "regeneration repaired it: {back}");
    assert_eq!(back["sha256"], cur_sha, "the same bytes came back");
    let on_disk = std::fs::read(&blob_path).expect("read the repaired blob");
    assert_eq!(on_disk, original, "the corrupted file was rewritten");
    let r = c
        .get(format!("{}/items/{item}/outputs/{cur_id}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "the repaired output downloads");
    let body = r.bytes().await.expect("body");
    assert_eq!(&body[..], &original[..], "the served bytes are the recorded ones");

    // A recorded output whose stored file is gone is not found (404), not a
    // storage error — and a regeneration writes the file back.
    std::fs::remove_file(&blob_path).expect("remove the blob");
    let r = c
        .get(format!("{}/items/{item}/outputs/{cur_id}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "a missing stored file is 404");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/outputs/regenerate"),
        &ed,
        Some(json!({ "kind": "step" })),
    )
    .await;
    assert!(s.is_success(), "regenerate after the loss: {s} {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "regenerate job: {job}");
    let r = c
        .get(format!("{}/items/{item}/outputs/{cur_id}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "the regenerated output downloads");
    let body = r.bytes().await.expect("body");
    assert_eq!(&body[..], &original[..], "the bytes are the recorded ones");
}

/// SolidCraft rebuilt a design with another body shape, so its flat pattern carries the texts on
/// the outputs and the nests that use it warn. The match is by source version and DXF sha. A
/// repaired design with the same DXF bytes has no warning, and a nest that pinned the old
/// version keeps it. The warning never refuses a nest.
#[tokio::test]
#[ignore]
async fn e2e_item_outputs_rebuilt_design_warns_on_outputs_and_nests() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;

    // Two items. The first design holds the text that the fake CLI answers with a rebuilt body.
    let mut items: Vec<String> = Vec::new();
    // Each item has its own file name, because a project keeps one item for each file path.
    for (description, bytes, filename) in [
        ("Rebuilt plate", &b"design v1 REBUILT-TEST plate"[..], "rebuilt-plate.sc"),
        ("Plain plate", &b"design plain plate"[..], "plain-plate.sc"),
    ] {
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/projects/{project}/items"),
            &ed,
            Some(json!({ "description": description })),
        )
        .await;
        assert!(s.is_success(), "create item: {s} {v}");
        let item = v["item"]["id"].as_str().expect("item").to_string();
        checkin(&c, &ed, &item, bytes, filename).await;
        items.push(item);
    }
    let first = items[0].clone();
    let second = items[1].clone();

    // The flat pattern of each item.
    for item in [&first, &second] {
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/items/{item}/flat-pattern/generate"),
            &ed,
            Some(json!({})),
        )
        .await;
        assert!(s.is_success(), "generate: {s} {v}");
        let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
        assert_eq!(job["status"], "done", "generate job: {job}");
    }

    // The first flat pattern carries SolidCraft's text, in both lists. The second has none.
    let outs = wait_output(&c, &ed, &first, |o| o["kind"] == "flat_pattern_dxf").await;
    let o1 = outs
        .iter()
        .find(|o| o["kind"] == "flat_pattern_dxf")
        .expect("flat pattern output");
    let differently = o1["rebuilt_differently"].as_array().expect("array");
    let bodies = o1["rebuilt_bodies"].as_array().expect("array");
    assert_eq!(differently.len(), 1, "{o1}");
    assert_eq!(bodies.len(), 1, "{o1}");
    assert!(
        differently[0]
            .as_str()
            .unwrap_or("")
            .starts_with("Panel came out differently"),
        "{o1}"
    );
    assert_eq!(bodies[0], differently[0], "{o1}");
    let sha1 = o1["sha256"].as_str().expect("sha").to_string();

    let outs2 = wait_output(&c, &ed, &second, |o| o["kind"] == "flat_pattern_dxf").await;
    let o2 = outs2
        .iter()
        .find(|o| o["kind"] == "flat_pattern_dxf")
        .expect("flat pattern output");
    assert!(o2["rebuilt_differently"].as_array().expect("array").is_empty(), "{o2}");
    assert!(o2["rebuilt_bodies"].as_array().expect("array").is_empty(), "{o2}");
    assert!(o2["inputs"].get("rebuilt_differently").is_none(), "{o2}");

    // Validate both items. The first part carries the texts. `ok` is what it is without them.
    let nest_body = json!({
        "name": format!("rebuilt-{key}"),
        "project_id": project,
        "stock_width_mm": 1000.0,
        "stock_height_mm": 500.0,
        "parts": [
            { "item_id": first, "quantity": 1 },
            { "item_id": second, "quantity": 1 },
        ],
    });
    let (s, v) = send(&c, Method::POST, "/laser-nests/validate", &ed, Some(nest_body.clone())).await;
    assert!(s.is_success(), "validate: {s} {v}");
    assert_eq!(v["problems"], json!([]), "{v}");
    assert_eq!(v["ok"], json!(true), "the rebuilt design does not change ok: {v}");
    let rebuilt = v["rebuilt_parts"].as_array().expect("rebuilt_parts").clone();
    assert_eq!(rebuilt.len(), 1, "{v}");
    assert_eq!(rebuilt[0]["item_id"], json!(first), "{v}");
    let part_number = v["parts"][0]["part_number"].as_str().expect("part number").to_string();
    assert_eq!(rebuilt[0]["part_number"], json!(part_number), "{v}");
    assert_eq!(rebuilt[0]["rebuilt_bodies"].as_array().map(Vec::len), Some(1), "{v}");
    let v1_id = rebuilt[0]["file_version_id"].clone();
    assert_eq!(v["parts"][0]["rebuilt_bodies"].as_array().map(Vec::len), Some(1), "{v}");
    assert!(v["parts"][1]["rebuilt_bodies"].as_array().expect("array").is_empty(), "{v}");

    // Create the nest. It answers 202 with the same warning and does not refuse.
    let (s, v) = send(&c, Method::POST, "/laser-nests", &ed, Some(nest_body.clone())).await;
    assert_eq!(s, StatusCode::ACCEPTED, "create: {v}");
    let created = v["rebuilt_parts"].as_array().expect("rebuilt_parts").clone();
    assert_eq!(created.len(), 1, "{v}");
    assert_eq!(created[0]["item_id"], json!(first), "{v}");
    let nest_id = v["nest"]["id"].as_str().expect("nest id").to_string();

    // The nest detail: the part entries carry the arrays, and the list has the first item.
    let (s, v) = send(&c, Method::GET, &format!("/laser-nests/{nest_id}"), &ed, None).await;
    assert!(s.is_success(), "detail: {s} {v}");
    let detail_rebuilt = v["detail"]["rebuilt_parts"].as_array().expect("rebuilt_parts");
    assert_eq!(detail_rebuilt.len(), 1, "{v}");
    assert_eq!(detail_rebuilt[0]["item_id"], json!(first), "{v}");
    let lines = v["detail"]["parts"].as_array().expect("parts");
    let first_line = lines
        .iter()
        .find(|p| p["item_id"] == json!(first))
        .expect("first part");
    let second_line = lines
        .iter()
        .find(|p| p["item_id"] == json!(second))
        .expect("second part");
    assert_eq!(first_line["rebuilt_bodies"].as_array().map(Vec::len), Some(1), "{v}");
    assert!(second_line["rebuilt_bodies"].as_array().expect("array").is_empty(), "{v}");

    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/laser-nests?project_id={project}"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "list: {s} {v}");
    let row = v["nests"]
        .as_array()
        .expect("nests")
        .iter()
        .find(|n| n["id"] == json!(nest_id))
        .expect("the new nest is listed");
    let listed = row["rebuilt_parts"].as_array().expect("rebuilt_parts");
    assert_eq!(listed.len(), 1, "{row}");
    assert_eq!(listed[0]["item_id"], json!(first), "{row}");

    // The repair: a new version with the same DXF bytes, so SolidCraft flattens it the same way.
    checkin(&c, &ed, &first, b"design v1 REPAIRED-ABC plate", "rebuilt-plate.sc").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{first}/flat-pattern/generate"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "generate after repair: {s} {v}");
    let job = wait_job(&c, &ed, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(job["status"], "done", "generate job: {job}");
    let outs = outputs_of(&c, &ed, &first).await;
    let fresh = outs
        .iter()
        .find(|o| o["kind"] == "flat_pattern_dxf" && o["source_version_seq"] == 2)
        .expect("a flat pattern of version 2");
    assert_eq!(fresh["sha256"], json!(sha1), "the same DXF bytes: {fresh}");
    assert!(fresh["rebuilt_differently"].as_array().expect("array").is_empty(), "{fresh}");
    assert!(fresh["rebuilt_bodies"].as_array().expect("array").is_empty(), "{fresh}");

    // A new validate pins the repaired version: no warning.
    let (s, v) = send(&c, Method::POST, "/laser-nests/validate", &ed, Some(nest_body)).await;
    assert!(s.is_success(), "validate after repair: {s} {v}");
    assert!(v["rebuilt_parts"].as_array().expect("rebuilt_parts").is_empty(), "{v}");

    // The nest from before the repair still pins the old version, so it keeps the warning.
    let (s, v) = send(&c, Method::GET, &format!("/laser-nests/{nest_id}"), &ed, None).await;
    assert!(s.is_success(), "detail after repair: {s} {v}");
    let kept = v["detail"]["rebuilt_parts"].as_array().expect("rebuilt_parts");
    assert_eq!(kept.len(), 1, "{v}");
    assert_eq!(kept[0]["item_id"], json!(first), "{v}");
    assert_eq!(kept[0]["file_version_id"], v1_id, "the nest keeps its pinned version: {v}");
}
