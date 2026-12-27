//! End-to-end check of release PDFs (issue #86): a release of a drawing makes one PDF for
//! each drawing of the release, one PDF stays for each release label, a retry makes no second
//! row, a download is named for the release and the drawing, and a release of a part makes the
//! PDF of the drawing that is drawn from its version. A newer version of a drawing gives no
//! second PDF to a release that already has one or that pins the drawing (steps 7c and 7d).
//! A hard delete never takes a release PDF from an item that stays (the last test of the file).
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   The server started with PDM_SOLVECRAFT_CLI pointing at
//!   tests/fixtures/fake-outputs-cli.sh (the fake CLI writes the drawing PDF without a CAD
//!   kernel; see the fixture's header).
//!
//! Run against a disposable server, never one people use: it creates users, a project, two
//! items and jobs. Like e2e_item_outputs it turns the org's release-approval gate off so the
//! release is direct.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sha2::Digest;
use std::time::Duration;

/// Every test of this file holds this lock for its whole run, because each one changes an
/// organization setting and `cargo test` runs the tests of one binary at the same time.
static ORG_SETTINGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        Some(json!({ "email": format!("drawings-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-release-drawings" })),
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
        Some(json!({ "name": format!("drawings-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    v["project"]["id"].as_str().expect("project").to_string()
}

async fn new_item(c: &Client, token: &str, project: &str, description: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": description })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    v["item"]["id"].as_str().expect("item").to_string()
}

/// The head version id of an item.
async fn head_version(c: &Client, token: &str, item: &str) -> String {
    let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    detail["head_version"]["id"]
        .as_str()
        .expect("head version id")
        .to_string()
}

/// Check in `bytes` as a new head version of `item` under `filename`. The check-in builds on
/// the version the item shows now, as the portal does. `references` names the versions the new
/// version uses (`[{version_id, kind, occurrences}]`); none when `None`.
async fn checkin(
    c: &Client,
    token: &str,
    item: &str,
    bytes: &[u8],
    filename: &str,
    references: Option<Value>,
) {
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
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": filename,
        "base_version": base_seq,
    });
    if let Some(refs) = references {
        body["references"] = refs;
    }
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(body),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
}

/// Release a version of an item. Returns the revision id and its label.
async fn release(c: &Client, token: &str, item: &str, version: &str, kind: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(json!({ "version_id": version, "kind": kind })),
    )
    .await;
    assert!(s.is_success(), "release {kind}: {s} {v}");
    let id = v["revision"]["id"].as_str().expect("revision id").to_string();
    let label = v["revision"]["label"].as_str().expect("revision label").to_string();
    (id, label)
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

/// Ask the server to make the release PDFs of one release (as an admin), and wait for the job.
async fn make_drawings(c: &Client, revision: &str) -> Value {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/releases/{revision}/drawings"),
        &admin_token(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "make drawings: {v}");
    let job_id = v["job_id"].as_str().expect("job id").to_string();
    wait_job(c, &admin_token(), &job_id).await
}

/// The item's recorded outputs (as GET /items/{id}/outputs returns them).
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

/// The PDF rows of an item's outputs.
fn pdf_rows(outputs: &[Value]) -> Vec<Value> {
    outputs
        .iter()
        .filter(|o| o["kind"] == "pdf")
        .cloned()
        .collect()
}

#[tokio::test]
#[ignore]
async fn e2e_release_drawings_make_one_pdf_per_drawing_and_release() {
    let _settings = ORG_SETTINGS.lock().await;
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;
    // The release is direct, not gated on approval (as e2e_item_outputs does).
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release approval gate");

    // 1. The part and its drawing. The part is a design with no drawing inside: a ZIP with no
    //    entries. The drawing is a .scdwg that draws the part and uses its version.
    let part = new_item(&c, &ed, &project, "Drawing plate").await;
    let drawing = new_item(&c, &ed, &project, "Drawing sheet").await;
    let mut empty_zip = b"PK\x05\x06".to_vec();
    empty_zip.extend_from_slice(&[0u8; 18]);
    checkin(&c, &ed, &part, &empty_zip, "plate.sc", None).await;
    let part_v1 = head_version(&c, &ed, &part).await;
    let drawing_json = br#"{"format":"solidcraft-drawing/30","id":"d1","name":"PlateDwg","sources":[{"id":"s1","path":"../plate.sc"}]}"#;
    let refs = json!([{ "version_id": part_v1, "kind": "drawing", "occurrences": 1 }]);
    checkin(&c, &ed, &drawing, drawing_json, "plate.scdwg", Some(refs)).await;
    let drawing_v1 = head_version(&c, &ed, &drawing).await;

    // 2. Release the drawing twice: a preliminary release, then a production release.
    let (p1_id, p1_label) = release(&c, &ed, &drawing, &drawing_v1, "preliminary").await;
    let (prod_id, prod_label) = release(&c, &ed, &drawing, &drawing_v1, "production").await;
    assert_ne!(p1_label, prod_label, "two labels for one version");

    // 3. The editor may not make the PDFs. An admin does, for each release.
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/releases/{p1_id}/drawings"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an editor may not make release PDFs");
    let job = make_drawings(&c, &p1_id).await;
    assert_eq!(job["status"], "done", "preliminary PDF job: {job}");
    let job = make_drawings(&c, &prod_id).await;
    assert_eq!(job["status"], "done", "production PDF job: {job}");

    // 4. The drawing has one PDF for each release: the same drawing, another label, another hash.
    let outs = outputs_of(&c, &ed, &drawing).await;
    let pdfs = pdf_rows(&outs);
    assert_eq!(pdfs.len(), 2, "one PDF for each release: {outs:?}");
    for o in &pdfs {
        assert_eq!(o["state"], "current", "a release PDF is never stale: {o}");
        assert_eq!(o["drawing"], "d1", "{o}");
        assert_eq!(o["drawing_name"], "PlateDwg", "{o}");
        assert_eq!(o["source_version_id"], drawing_v1.as_str(), "{o}");
    }
    let p1_row = pdfs
        .iter()
        .find(|o| o["release"]["label"] == p1_label.as_str())
        .expect("the preliminary PDF");
    let prod_row = pdfs
        .iter()
        .find(|o| o["release"]["label"] == prod_label.as_str())
        .expect("the production PDF");
    assert_eq!(p1_row["release"]["id"], p1_id.as_str(), "{p1_row}");
    assert_eq!(prod_row["release"]["id"], prod_id.as_str(), "{prod_row}");
    assert_ne!(p1_row["sha256"], prod_row["sha256"], "the two PDFs differ");

    // 5. A second request for the preliminary release makes no second row.
    let job = make_drawings(&c, &p1_id).await;
    assert_eq!(job["status"], "done", "repeat PDF job: {job}");
    let pdfs = pdf_rows(&outputs_of(&c, &ed, &drawing).await);
    assert_eq!(pdfs.len(), 2, "a repeat adds no PDF: {pdfs:?}");

    // 6. The download is a PDF, named for the release and the drawing.
    let r = c
        .get(format!(
            "{}/items/{drawing}/outputs/{}",
            base(),
            p1_row["id"].as_str().expect("output id")
        ))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "download the PDF");
    let disposition = r
        .headers()
        .get("content-disposition")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(disposition.contains(&p1_label), "file name holds the label: {disposition}");
    let bytes = r.bytes().await.expect("PDF bytes");
    assert!(bytes.starts_with(b"%PDF"), "the download is a PDF");

    // 7. A release of the part makes the PDF of the drawing that is drawn from its version.
    let (part_rel_id, part_label) = release(&c, &ed, &part, &part_v1, "production").await;
    let job = make_drawings(&c, &part_rel_id).await;
    assert_eq!(job["status"], "done", "part release PDF job: {job}");
    let part_outs = outputs_of(&c, &ed, &part).await;
    let part_pdfs = pdf_rows(&part_outs);
    assert_eq!(part_pdfs.len(), 1, "one PDF for the part release: {part_outs:?}");
    assert_eq!(part_pdfs[0]["source_version_id"], drawing_v1.as_str(), "drawn from");
    assert_eq!(part_pdfs[0]["release"]["label"], part_label.as_str(), "{part_pdfs:?}");

    // 7b. A second version of the part is released. The drawing still refers to the first
    //     version, so its PDF draws the second version and pins the first. The drawing gets no
    //     new version.
    let mut second_zip = b"PK\x05\x06".to_vec();
    second_zip.extend_from_slice(&[0u8; 16]);
    second_zip.extend_from_slice(&2u16.to_le_bytes());
    second_zip.extend_from_slice(b"v2");
    checkin(&c, &ed, &part, &second_zip, "plate.sc", None).await;
    let part_v2 = head_version(&c, &ed, &part).await;
    assert_ne!(part_v2, part_v1, "the part has a second version");
    let (part_v2_rel_id, part_v2_label) = release(&c, &ed, &part, &part_v2, "production").await;
    let job = make_drawings(&c, &part_v2_rel_id).await;
    assert_eq!(job["status"], "done", "second part release PDF job: {job}");
    assert_eq!(
        head_version(&c, &ed, &drawing).await,
        drawing_v1,
        "the drawing gets no new version"
    );
    let part_outs = outputs_of(&c, &ed, &part).await;
    let v2_row = pdf_rows(&part_outs)
        .into_iter()
        .find(|o| o["release"]["id"] == part_v2_rel_id.as_str())
        .expect("the PDF of the second part release");
    assert_eq!(v2_row["release"]["label"], part_v2_label.as_str(), "{v2_row}");
    assert_eq!(
        v2_row["inputs"]["sources"][0]["version_id"],
        part_v2.as_str(),
        "the PDF draws the released version: {v2_row}"
    );
    assert_eq!(
        v2_row["inputs"]["sources"][0]["pinned_version_id"],
        part_v1.as_str(),
        "the PDF names the version the drawing pinned: {v2_row}"
    );

    // 7c. The drawing gets a second version that refers to the second part version. The second
    //     part release runs again. It adds no PDF, because the drawing already has a PDF of it.
    let drawing_v2_json = br#"{"format":"solidcraft-drawing/30","id":"d1","name":"PlateDwg","note":"v2","sources":[{"id":"s1","path":"../plate.sc"}]}"#;
    let refs = json!([{ "version_id": part_v2, "kind": "drawing", "occurrences": 1 }]);
    checkin(&c, &ed, &drawing, drawing_v2_json, "plate.scdwg", Some(refs)).await;
    let drawing_v2 = head_version(&c, &ed, &drawing).await;
    assert_ne!(drawing_v2, drawing_v1, "the drawing has a second version");
    let job = make_drawings(&c, &part_v2_rel_id).await;
    assert_eq!(job["status"], "done", "repeat second part release PDF job: {job}");
    let v2_pdfs: Vec<Value> = pdf_rows(&outputs_of(&c, &ed, &part).await)
        .into_iter()
        .filter(|o| o["release"]["id"] == part_v2_rel_id.as_str())
        .collect();
    assert_eq!(v2_pdfs.len(), 1, "one PDF of the second part release: {v2_pdfs:?}");
    assert_eq!(
        v2_pdfs[0]["source_version_id"],
        drawing_v1.as_str(),
        "a newer drawing version adds no PDF: {}",
        v2_pdfs[0]
    );

    // 7d. The drawing is linked to the part as a shared document, and the part is released. The
    //     server refuses a second production release of one version, so the part gets a third
    //     version, and that version is released. The release pins the drawing's second version.
    //     Then the drawing gets a third version and the release runs again. The PDF draws the
    //     pinned version, not the newer one.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{part}/document-links"),
        &ed,
        Some(json!({ "document_id": drawing })),
    )
    .await;
    assert!(s.is_success(), "link the drawing as a document of the part: {s} {v}");
    let mut third_zip = b"PK\x05\x06".to_vec();
    third_zip.extend_from_slice(&[0u8; 16]);
    third_zip.extend_from_slice(&2u16.to_le_bytes());
    third_zip.extend_from_slice(b"v3");
    checkin(&c, &ed, &part, &third_zip, "plate.sc", None).await;
    let part_v3 = head_version(&c, &ed, &part).await;
    assert_ne!(part_v3, part_v2, "the part has a third version");
    let (part_v3_rel_id, part_v3_label) = release(&c, &ed, &part, &part_v3, "production").await;
    let drawing_v3_json = br#"{"format":"solidcraft-drawing/30","id":"d1","name":"PlateDwg","note":"v3","sources":[{"id":"s1","path":"../plate.sc"}]}"#;
    let refs = json!([{ "version_id": part_v3, "kind": "drawing", "occurrences": 1 }]);
    checkin(&c, &ed, &drawing, drawing_v3_json, "plate.scdwg", Some(refs)).await;
    let drawing_v3 = head_version(&c, &ed, &drawing).await;
    assert_ne!(drawing_v3, drawing_v2, "the drawing has a third version");
    let job = make_drawings(&c, &part_v3_rel_id).await;
    assert_eq!(job["status"], "done", "third part release PDF job: {job}");
    let v3_pdfs: Vec<Value> = pdf_rows(&outputs_of(&c, &ed, &part).await)
        .into_iter()
        .filter(|o| o["release"]["id"] == part_v3_rel_id.as_str())
        .collect();
    assert_eq!(v3_pdfs.len(), 1, "one PDF of the third part release: {v3_pdfs:?}");
    assert_eq!(
        v3_pdfs[0]["release"]["label"],
        part_v3_label.as_str(),
        "{}",
        v3_pdfs[0]
    );
    assert_eq!(
        v3_pdfs[0]["source_version_id"],
        drawing_v2.as_str(),
        "the PDF draws the drawing version that the release pinned: {}",
        v3_pdfs[0]
    );

    // 8. Another organization's release, or no release, is not found.
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/releases/{}/drawings", uuid::Uuid::new_v4()),
        &admin_token(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown release is not found");
}

/// Check in a new version of a drawing that draws the part at `part_version`. Returns the new
/// head version id. `name` changes the content, so each version has its own hash.
async fn checkin_drawing(c: &Client, token: &str, item: &str, part_version: &str, name: &str) -> String {
    let body = format!(
        r#"{{"format":"solidcraft-drawing/30","id":"d1","name":"{name}","sources":[{{"id":"s1","path":"../plate.sc"}}]}}"#
    );
    let refs = json!([{ "version_id": part_version, "kind": "drawing", "occurrences": 1 }]);
    // Each drawing gets a file name of its own: file names are unique within a project.
    checkin(c, token, item, body.as_bytes(), &format!("{name}.scdwg"), Some(refs)).await;
    head_version(c, token, item).await
}

/// Set the release drawing PDF setting. Returns the status and the answer.
async fn set_drawing_setting(c: &Client, token: &str, on: bool) -> (StatusCode, Value) {
    send(
        c,
        Method::PUT,
        "/settings/release-drawing-pdf",
        token,
        Some(json!({ "release_drawing_pdf": on })),
    )
    .await
}

/// Set the release approval gate. The answer is not checked here.
async fn set_approval_gate(c: &Client, on: bool) {
    let (s, _) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release approval gate {on}");
}

/// Poll the item's outputs (up to 60 s) until a PDF of the release `label` appears.
async fn wait_pdf_row(c: &Client, token: &str, item: &str, label: &str) -> Value {
    for _ in 0..60 {
        let rows = pdf_rows(&outputs_of(c, token, item).await);
        if let Some(row) = rows.into_iter().find(|o| o["release"]["label"] == label) {
            return row;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("no PDF of release {label} in 60 s");
}

#[tokio::test]
#[ignore]
async fn e2e_release_drawings_setting_queues_a_job_at_release() {
    let _settings = ORG_SETTINGS.lock().await;
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;
    set_approval_gate(&c, false).await;

    let part = new_item(&c, &ed, &project, "Drawing plate").await;
    let drawing = new_item(&c, &ed, &project, "Drawing sheet").await;
    let mut empty_zip = b"PK\x05\x06".to_vec();
    empty_zip.extend_from_slice(&[0u8; 18]);
    checkin(&c, &ed, &part, &empty_zip, "plate.sc", None).await;
    let part_v1 = head_version(&c, &ed, &part).await;
    let drawing_v1 = checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwg1").await;

    // 1. The setting is off (the default is off too). A release queues no job.
    let (s, v) = set_drawing_setting(&c, &admin_token(), false).await;
    assert_eq!(s, StatusCode::OK, "setting off: {v}");
    assert_eq!(v["release_drawing_pdf"], false, "{v}");
    release(&c, &ed, &drawing, &drawing_v1, "production").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let outs = outputs_of(&c, &ed, &drawing).await;
    assert!(pdf_rows(&outs).is_empty(), "no PDF while the setting is off: {outs:?}");

    // 2. The setting is on. Only an admin may change it, and any member may read it.
    let (s, v) = set_drawing_setting(&c, &admin_token(), true).await;
    assert_eq!(s, StatusCode::OK, "setting on: {v}");
    let (s, _) = set_drawing_setting(&c, &ed, true).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an editor may not change the setting");
    let (s, v) = send(&c, Method::GET, "/settings/release-drawing-pdf", &ed, None).await;
    assert_eq!(s, StatusCode::OK, "read the setting: {v}");
    assert_eq!(v["release_drawing_pdf"], true, "{v}");
    let drawing_v2 = checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwg2").await;
    let (_, prod_label) = release(&c, &ed, &drawing, &drawing_v2, "production").await;
    wait_pdf_row(&c, &ed, &drawing, &prod_label).await;

    // 3. A preliminary release with the setting on queues a job too. A version that has a
    //    production release gets no preliminary one, so this uses a new version.
    let drawing_v2b = checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwg2b").await;
    let (_, prelim_label) = release(&c, &ed, &drawing, &drawing_v2b, "preliminary").await;
    assert!(prelim_label.starts_with('P'), "a preliminary label: {prelim_label}");
    wait_pdf_row(&c, &ed, &drawing, &prelim_label).await;

    // 4. An approval decision makes the release, and the release queues its job.
    set_approval_gate(&c, true).await;
    let drawing_v3 = checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwg3").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{drawing}/release"),
        &ed,
        Some(json!({ "version_id": drawing_v3, "kind": "production" })),
    )
    .await;
    assert!(s.is_success(), "gated release: {s} {v}");
    let request = v["approval_request"]["id"]
        .as_str()
        .expect("approval request id")
        .to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin_token(),
        Some(json!({ "decision": "approve" })),
    )
    .await;
    assert!(s.is_success(), "approve: {s} {v}");
    let approved_label = v["revision"]["label"]
        .as_str()
        .expect("approved revision label")
        .to_string();
    wait_pdf_row(&c, &ed, &drawing, &approved_label).await;
    set_approval_gate(&c, false).await;

    // 5. A refused release (a second production release of one version) queues no job.
    let before = pdf_rows(&outputs_of(&c, &ed, &drawing).await).len();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{drawing}/release"),
        &ed,
        Some(json!({ "version_id": drawing_v2, "kind": "production" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "a second production release is refused: {v}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = pdf_rows(&outputs_of(&c, &ed, &drawing).await).len();
    assert_eq!(after, before, "a refused release adds no PDF");

    // Leave the setting off, as the org had it.
    let (s, _) = set_drawing_setting(&c, &admin_token(), false).await;
    assert_eq!(s, StatusCode::OK, "setting off again");
}

/// A service account and its first token: the token value.
async fn service_token(c: &Client, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/service-accounts",
        &admin_token(),
        Some(json!({ "name": format!("drawings-erp-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create service account: {s} {v}");
    let id = v["service_account"]["id"].as_str().expect("account id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/service-accounts/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "drawings-token" })),
    )
    .await;
    assert!(s.is_success(), "issue token: {s} {v}");
    v["token"].as_str().expect("token").to_string()
}

#[tokio::test]
#[ignore]
async fn e2e_release_drawings_read_routes_and_feed() {
    let _settings = ORG_SETTINGS.lock().await;
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;
    set_approval_gate(&c, false).await;
    // The setting is off, so the release queues no job: the state is none until an admin asks.
    let (s, v) = set_drawing_setting(&c, &admin_token(), false).await;
    assert_eq!(s, StatusCode::OK, "setting off: {v}");

    let part = new_item(&c, &ed, &project, "Drawing plate").await;
    let drawing = new_item(&c, &ed, &project, "Drawing sheet").await;
    let mut empty_zip = b"PK\x05\x06".to_vec();
    empty_zip.extend_from_slice(&[0u8; 18]);
    checkin(&c, &ed, &part, &empty_zip, "plate.sc", None).await;
    let part_v1 = head_version(&c, &ed, &part).await;
    let drawing_v1 = checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwgRead").await;
    let (rev, _) = release(&c, &ed, &drawing, &drawing_v1, "production").await;

    // 1. Before any job: no PDF, state none.
    let (s, v) = send(&c, Method::GET, &format!("/releases/{rev}/drawings"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "list before any job: {v}");
    assert_eq!(v["state"], "none", "{v}");
    assert_eq!(v["drawings"].as_array().map(Vec::len), Some(0), "{v}");
    assert!(v["job_id"].is_null(), "{v}");
    let (_, entry) = send(&c, Method::GET, &format!("/releases/{rev}"), &ed, None).await;
    assert_eq!(entry["drawings"]["state"], "none", "{entry}");
    assert_eq!(entry["drawings"]["count"], 0, "{entry}");

    // 2. An admin makes the PDF. The read says ready, and the url gives the bytes.
    let job = make_drawings(&c, &rev).await;
    assert_eq!(job["status"], "done", "PDF job: {job}");
    let (s, v) = send(&c, Method::GET, &format!("/releases/{rev}/drawings"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "list after the job: {v}");
    assert_eq!(v["state"], "ready", "{v}");
    assert!(v["error"].is_null(), "{v}");
    assert_eq!(v["release_id"], rev.as_str(), "{v}");
    let drawings = v["drawings"].as_array().expect("drawings").clone();
    assert_eq!(drawings.len(), 1, "one drawing PDF: {v}");
    let d = &drawings[0];
    assert_eq!(d["name"], "PlateDwgRead", "{d}");
    // The admin route made this PDF, not the release, so it counts as made later.
    assert_eq!(d["made_later"], true, "{d}");
    let url = d["url"].as_str().expect("url").to_string();
    assert_eq!(url, format!("/releases/{rev}/drawings/{}", d["output_id"].as_str().expect("id")));
    let r = c
        .get(format!("{}{url}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "download the release PDF");
    let bytes = r.bytes().await.expect("PDF bytes");
    assert!(bytes.starts_with(b"%PDF"), "the download is a PDF");
    let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
    assert_eq!(digest, d["sha256"].as_str().expect("sha256"), "the bytes match the record");

    // 3. The release entry shows the same state and count.
    let (_, entry) = send(&c, Method::GET, &format!("/releases/{rev}"), &ed, None).await;
    assert_eq!(entry["drawings"]["state"], "ready", "{entry}");
    assert_eq!(entry["drawings"]["count"], 1, "{entry}");

    // 4. A service token reads the list and the file, and no item route.
    let svc = service_token(&c, &key).await;
    let (s, v) = send(&c, Method::GET, &format!("/releases/{rev}/drawings"), &svc, None).await;
    assert_eq!(s, StatusCode::OK, "service token lists the PDFs: {v}");
    let r = c
        .get(format!("{}{url}", base()))
        .bearer_auth(&svc)
        .send()
        .await
        .expect("service download");
    assert_eq!(r.status(), StatusCode::OK, "service token downloads the PDF");
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/{drawing}/outputs"),
        &svc,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a service token may not list item outputs");

    // 5. Another release (a random id) is not found on either route.
    let other = uuid::Uuid::new_v4();
    let (s, _) = send(&c, Method::GET, &format!("/releases/{other}/drawings"), &admin_token(), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown release has no PDF list");
    let r = c
        .get(format!("{}/releases/{other}/drawings/{}", base(), uuid::Uuid::new_v4()))
        .bearer_auth(&admin_token())
        .send()
        .await
        .expect("unknown download");
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "an unknown release has no PDF file");

    // 6. Another drawing has a second release and its PDF. Each release route refuses the PDF
    //    of the other release, although both releases are in this organization.
    let drawing2 = new_item(&c, &ed, &project, "Drawing sheet two").await;
    let drawing2_v1 = checkin_drawing(&c, &ed, &drawing2, &part_v1, "PlateDwgReadTwo").await;
    let (rev2, _) = release(&c, &ed, &drawing2, &drawing2_v1, "production").await;
    let job = make_drawings(&c, &rev2).await;
    assert_eq!(job["status"], "done", "second release PDF job: {job}");
    let (s, v2) = send(&c, Method::GET, &format!("/releases/{rev2}/drawings"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "list the second release: {v2}");
    let out2 = v2["drawings"][0]["output_id"].as_str().expect("second PDF id").to_string();
    let out1 = d["output_id"].as_str().expect("first PDF id").to_string();
    let r = c
        .get(format!("{}/releases/{rev}/drawings/{out2}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("PDF of the second release on the first release");
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "a PDF of another release is not found");
    let r = c
        .get(format!("{}/releases/{rev2}/drawings/{out1}", base()))
        .bearer_auth(&ed)
        .send()
        .await
        .expect("PDF of the first release on the second release");
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "a PDF of another release is not found");
}

/// The part number of an item, as GET /items/{id} gives it.
async fn item_part_number(c: &Client, token: &str, item: &str) -> String {
    let (s, v) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    assert_eq!(s, StatusCode::OK, "read item: {v}");
    v["item"]["part_number"].as_str().expect("part number").to_string()
}

/// The SHA-256 of a release PDF as the server sends it at `url`.
async fn download_digest(c: &Client, token: &str, url: &str) -> String {
    let r = c
        .get(format!("{}{url}", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "download {url}");
    let bytes = r.bytes().await.expect("PDF bytes");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

#[tokio::test]
#[ignore]
async fn e2e_a_hard_delete_keeps_the_release_pdfs_of_other_items() {
    let _settings = ORG_SETTINGS.lock().await;
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let project = new_project(&c, &ed, &key).await;
    set_approval_gate(&c, false).await;
    // The setting is off, so the releases here queue no job. The admin makes the PDF below.
    let (s, v) = set_drawing_setting(&c, &admin_token(), false).await;
    assert_eq!(s, StatusCode::OK, "setting off: {v}");

    // 1. A part, and a drawing that draws it. A release of the part makes the PDF of the drawing.
    let part = new_item(&c, &ed, &project, "Drawing plate").await;
    let drawing = new_item(&c, &ed, &project, "Drawing sheet").await;
    let mut empty_zip = b"PK\x05\x06".to_vec();
    empty_zip.extend_from_slice(&[0u8; 18]);
    checkin(&c, &ed, &part, &empty_zip, "plate.sc", None).await;
    let part_v1 = head_version(&c, &ed, &part).await;
    checkin_drawing(&c, &ed, &drawing, &part_v1, "PlateDwgKeep").await;
    let (part_rel, part_label) = release(&c, &ed, &part, &part_v1, "production").await;
    let job = make_drawings(&c, &part_rel).await;
    assert_eq!(job["status"], "done", "part release PDF job: {job}");
    let (s, v) = send(&c, Method::GET, &format!("/releases/{part_rel}/drawings"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "list the release PDFs: {v}");
    let listed = v["drawings"].as_array().expect("drawings").clone();
    assert_eq!(listed.len(), 1, "one PDF of the part release: {v}");
    let url = listed[0]["url"].as_str().expect("url").to_string();
    let before = download_digest(&c, &ed, &url).await;
    let part_pn = item_part_number(&c, &ed, &part).await;
    let drawing_pn = item_part_number(&c, &ed, &drawing).await;

    // 2. An admin deletes the drawing. The PDF of another item's release is made from it, so
    //    the delete refuses and names both items and the release.
    let (s, v) = send(&c, Method::DELETE, &format!("/items/{drawing}"), &admin_token(), None).await;
    assert_eq!(s, StatusCode::CONFLICT, "the delete refuses: {v}");
    assert_eq!(v["error"]["reason"], "release_pdf_in_use", "{v}");
    let message = v["error"]["message"].as_str().expect("message");
    assert!(message.chars().count() <= 300, "the message is too long: {message}");
    assert!(message.contains(&drawing_pn), "{message}");
    assert!(message.contains(&format!("{part_pn} release {part_label}")), "{message}");

    // 3. The drawing stays, and the PDF still downloads with the same bytes.
    let (s, v) = send(&c, Method::GET, &format!("/items/{drawing}"), &ed, None).await;
    assert_eq!(s, StatusCode::OK, "the drawing stays: {v}");
    assert_eq!(download_digest(&c, &ed, &url).await, before, "the PDF bytes changed");

    // 4. A drawing with a release of its own: the delete works, and its release goes with it.
    let own = new_item(&c, &ed, &project, "Drawing own").await;
    let own_v1 = checkin_drawing(&c, &ed, &own, &part_v1, "PlateDwgOwn").await;
    let (own_rel, _) = release(&c, &ed, &own, &own_v1, "production").await;
    let job = make_drawings(&c, &own_rel).await;
    assert_eq!(job["status"], "done", "own release PDF job: {job}");
    let (s, v) = send(&c, Method::DELETE, &format!("/items/{own}"), &admin_token(), None).await;
    assert_eq!(s, StatusCode::OK, "the drawing with its own release goes: {v}");
    let (s, v) = send(&c, Method::GET, &format!("/releases/{own_rel}/drawings"), &ed, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "its release is gone: {v}");

    // 5. A drawing with a version and no release goes too.
    let plain = new_item(&c, &ed, &project, "Drawing plain").await;
    checkin_drawing(&c, &ed, &plain, &part_v1, "PlateDwgPlain").await;
    let (s, v) = send(&c, Method::DELETE, &format!("/items/{plain}"), &admin_token(), None).await;
    assert_eq!(s, StatusCode::OK, "the drawing with no release goes: {v}");

    // 6. The project goes with its part and its drawing.
    let (s, v) = send(&c, Method::DELETE, &format!("/projects/{project}"), &admin_token(), None).await;
    assert_eq!(s, StatusCode::OK, "the project goes: {v}");
}
