//! Live check of the streamed blob download: a whole `GET` and `HEAD` of a version blob over a raw
//! connection (the length, no chunked encoding, the digest and the bytes), downloads that stop part
//! way, and a missing version.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin token (it makes the project, the item and the blob)
//!
//! Run against a disposable server, never one people use: it creates a project and a blob in the
//! organization.
//!
//! Run:
//!   PDM_E2E=1 PDM_E2E_BASE=<server> PDM_E2E_ADMIN_TOKEN=<token> \
//!     cargo test --locked --release -p pdm-server --test e2e_blob_download -- --ignored

mod common;

use common::{admin_token, base, client, enabled, random_id, send, upload};
use reqwest::{Method, StatusCode};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type E2eResult = Result<(), Box<dyn Error + Send + Sync>>;

const MIB: usize = 1024 * 1024;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn sha_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn host_port() -> String {
    base()
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string()
}

/// The request bytes for one `GET` or `HEAD` with the admin token. The connection closes after the answer.
fn request_bytes(method: &str, path: &str, token: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        host_port()
    )
}

/// The lower-cased head and the body bytes of an answer.
fn split_answer(raw: &[u8]) -> Result<(String, Vec<u8>), Box<dyn Error + Send + Sync>> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("the answer has no end of head")?
        + 4;
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    Ok((head, raw[end..].to_vec()))
}

/// Send one request on a raw connection and read the answer to its end.
async fn raw_request(method: &str, path: &str, token: &str) -> Result<(String, Vec<u8>), Box<dyn Error + Send + Sync>> {
    let mut stream = TcpStream::connect(host_port()).await?;
    stream.write_all(request_bytes(method, path, token).as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    split_answer(&raw)
}

/// Read from `rd` until `want` bytes have arrived, 20 s at most.
async fn read_at_least<R: AsyncRead + Unpin>(rd: &mut R, want: usize) -> Result<(), Box<dyn Error + Send + Sync>> {
    let read = async {
        let mut seen = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        while seen < want {
            match rd.read(&mut buf).await? {
                0 => return Err::<(), Box<dyn Error + Send + Sync>>("the server closed the connection early".into()),
                n => seen += n,
            }
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .map_err(|_| "the download did not reach the first MiB")?
}

#[tokio::test]
#[ignore]
async fn blob_download_streams() -> E2eResult {
    if !enabled() {
        eprintln!("blob_download_streams: skipped, PDM_E2E is not 1");
        return Ok(());
    }
    let c = client();
    let admin = admin_token();
    let u = random_id().replace('-', "");
    let data = pattern(20 * MIB + 123);
    let sha = sha_hex(&data);
    let len = data.len();

    // Step 1: a project, an item, and a version whose blob is 20 MiB + 123 bytes.
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &admin,
        Some(json!({ "name": format!("BlobDownload-{u}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &admin,
        Some(json!({ "description": format!("blob download {u}") })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");

    let (s, blob) = upload(&c, &admin, data.clone()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    assert_eq!(blob["blob"]["sha256"].as_str(), Some(sha.as_str()));

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &admin,
        Some(json!({ "sha256": sha, "filename": format!("download-{u}.bin") })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");

    let (s, v) = send(&c, Method::DELETE, &format!("/items/{item}/checkout"), &admin, None).await;
    assert!(s.is_success(), "end checkout: {s} {v}");

    let (s, detail) = send(&c, Method::GET, &format!("/items/{item}"), &admin, None).await;
    assert_eq!(s, StatusCode::OK, "read item: {detail}");
    let version = detail["versions"][0]["id"].as_str().expect("version id").to_string();
    println!("step 1: item {item} has version {version} with blob {sha}");

    let path = format!("/versions/{version}/blob");

    // Step 2: a whole GET over a raw connection.
    let (head, body) = raw_request("GET", &path, &admin).await?;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains(&format!("content-length: {len}\r\n")), "{head}");
    assert!(!head.contains("transfer-encoding"), "{head}");
    assert!(head.contains("content-type: application/octet-stream\r\n"), "{head}");
    assert!(head.contains(&format!("content-digest: sha-256={sha}\r\n")), "{head}");
    assert_eq!(body.len(), len);
    assert_eq!(sha_hex(&body), sha);
    println!("step 2: 200, content-length {len}, no chunked encoding, bytes hash to the sha");

    // Step 3: a HEAD of the same route gives the same length and digest, and no body.
    let (head, body) = raw_request("HEAD", &path, &admin).await?;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains(&format!("content-length: {len}\r\n")), "{head}");
    assert!(head.contains(&format!("content-digest: sha-256={sha}\r\n")), "{head}");
    assert!(body.is_empty(), "a HEAD answer has no body");
    println!("step 3: HEAD 200 with the same content-length and digest, no body");

    // Step 4: five downloads that stop after the first MiB, then a whole download with the client.
    for _ in 0..5 {
        let mut stream = TcpStream::connect(host_port()).await?;
        stream.write_all(request_bytes("GET", &path, &admin).as_bytes()).await?;
        read_at_least(&mut stream, MIB).await?;
        drop(stream);
    }
    let resp = c
        .get(format!("{}{path}", base()))
        .bearer_auth(&admin)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let got = resp.bytes().await?;
    assert_eq!(got.as_ref(), data.as_slice());
    println!("step 4: five downloads stopped after 1 MiB, then a whole download gives the same bytes");

    // Step 5: a version that does not exist.
    let missing = format!("/versions/{}/blob", uuid::Uuid::new_v4());
    let (s, _) = send(&c, Method::GET, &missing, &admin, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    println!("step 5: 404 for a version that does not exist");

    Ok(())
}
