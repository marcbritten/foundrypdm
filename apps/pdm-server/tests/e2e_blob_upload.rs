//! Live check of the streamed `PUT /blobs` upload: whole uploads, the hash of what arrived, the
//! empty body, the limit by the header and as the body arrives, and an upload that stops part way.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE            (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_MAX_UPLOAD_BYTES (optional) the server's upload limit; default 2147483648
//!   PDM_E2E_DATABASE_URL     (optional) the server's database, for the partial-upload step
//!
//! Run against a disposable server, never one people use: it creates blobs in the organization.
//! After the run, the store folder must hold no `upload-<32 hex>` name (the runner checks it).

mod common;

use common::{admin_token, base, client, enabled, upload};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type E2eResult = Result<(), Box<dyn Error + Send + Sync>>;

const MIB: usize = 1024 * 1024;
const DEFAULT_LIMIT: u64 = 2_147_483_648;

fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len).map(|i| ((i % 251) as u8).wrapping_add(salt)).collect()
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

fn env_limit() -> u64 {
    std::env::var("PDM_E2E_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_LIMIT)
}

/// The limit when it is set and is 64 MiB or less. Step 5 sends the whole limit, so it runs only then.
fn small_limit_from_env() -> Option<u64> {
    let limit: u64 = std::env::var("PDM_E2E_MAX_UPLOAD_BYTES").ok()?.parse().ok()?;
    (limit <= (64 * MIB) as u64).then_some(limit)
}

/// The request head for `PUT /blobs`. `extra` holds header lines, each ending with CRLF.
fn request_head(extra: &str, token: &str) -> String {
    format!(
        "PUT /blobs HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n{extra}\r\n",
        host_port()
    )
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Read the status and the body of the answer. Stops at the end of the body, at the end of the
/// connection, or on a read error, so a server that resets the connection still gives its answer.
async fn read_answer<R: AsyncRead + Unpin>(rd: &mut R) -> Result<(u16, String), Box<dyn Error + Send + Sync>> {
    let mut buf: Vec<u8> = Vec::new();
    let read = async {
        let mut chunk = vec![0u8; 8192];
        loop {
            if header_end(&buf).is_some_and(|end| buf.len() >= end + content_length(&buf[..end])) {
                return;
            }
            match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(20), read).await;
    let end = header_end(&buf).ok_or("no answer from the server")?;
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("the answer has no status")?;
    Ok((status, String::from_utf8_lossy(&buf[end..]).into_owned()))
}

#[tokio::test]
#[ignore]
async fn blob_upload_streams() -> E2eResult {
    if !enabled() {
        eprintln!("blob_upload_streams: skipped, PDM_E2E is not 1");
        return Ok(());
    }
    let c = client();
    let token = admin_token();
    let data = pattern(20 * MIB + 123, 0);

    // Step 1: a whole upload, and the same bytes again.
    let (s1, v1) = upload(&c, &token, data.clone()).await;
    assert_eq!(s1, StatusCode::OK, "{v1}");
    assert_eq!(v1["blob"]["sha256"].as_str(), Some(sha_hex(&data).as_str()));
    assert_eq!(v1["blob"]["size_bytes"].as_u64(), Some(data.len() as u64));
    let (s1b, v1b) = upload(&c, &token, data.clone()).await;
    assert_eq!(s1b, StatusCode::OK, "{v1b}");
    assert_eq!(v1b["blob"]["id"], v1["blob"]["id"]);
    println!("step 1: 200, sha256 {}, same blob id on repeat", sha_hex(&data));

    // Step 2: one byte changed gives another hash, and the hash of what arrived.
    let mut changed = data.clone();
    changed[1000] ^= 0x5a;
    let (s2, v2) = upload(&c, &token, changed.clone()).await;
    assert_eq!(s2, StatusCode::OK, "{v2}");
    assert_eq!(v2["blob"]["sha256"].as_str(), Some(sha_hex(&changed).as_str()));
    assert_ne!(sha_hex(&changed), sha_hex(&data));
    println!("step 2: 200, the changed body hashes to its own sha256");

    // Step 3: an empty body is refused. PdmError::Validation maps to 422.
    let (s3, v3) = upload(&c, &token, Vec::new()).await;
    assert_eq!(s3, StatusCode::UNPROCESSABLE_ENTITY, "{v3}");
    assert!(v3.to_string().contains("empty upload"), "{v3}");
    println!("step 3: 422 for an empty body, names \"empty upload\"");

    // Step 4: over the limit by the Content-Length header. The server answers before it reads a body.
    let limit = env_limit();
    let mut s = TcpStream::connect(host_port()).await?;
    let head = request_head(&format!("Content-Length: {}\r\n", limit + 1), &token);
    s.write_all(head.as_bytes()).await?;
    let _ = s.write_all(&vec![7u8; 1000]).await;
    let (status, text) = read_answer(&mut s).await?;
    assert_eq!(status, 413, "{text}");
    assert!(text.contains("length limit exceeded"), "{text}");
    println!("step 4: {status} by the header");

    // Step 5: over the limit as the body arrives. Only with a small limit, because it sends the
    // whole limit. The answer can come before the end, so the sender stops once it arrives.
    if let Some(small) = small_limit_from_env() {
        let mut s = TcpStream::connect(host_port()).await?;
        s.write_all(request_head("Transfer-Encoding: chunked\r\n", &token).as_bytes())
            .await?;
        let (rd, mut wr) = s.into_split();
        let reader = tokio::spawn(async move {
            let mut rd = rd;
            read_answer(&mut rd).await
        });
        let total = small + 1;
        let block = vec![9u8; 64 * 1024];
        let mut sent: u64 = 0;
        while sent < total && !reader.is_finished() {
            let n = std::cmp::min(block.len() as u64, total - sent) as usize;
            let mut frame = format!("{n:x}\r\n").into_bytes();
            frame.extend_from_slice(&block[..n]);
            frame.extend_from_slice(b"\r\n");
            if wr.write_all(&frame).await.is_err() {
                break;
            }
            sent += n as u64;
        }
        if sent == total {
            let _ = wr.write_all(b"0\r\n\r\n").await;
        }
        let (status, text) = reader.await??;
        assert_eq!(status, 413, "{text}");
        assert!(text.contains("length limit exceeded"), "{text}");
        println!("step 5: {status} as the body arrived, limit {small} bytes");
    } else {
        println!("step 5: skipped, PDM_E2E_MAX_UPLOAD_BYTES is not set to 64 MiB or less");
    }

    // Step 6: an upload that stops part way leaves no blob. It sends 12 MiB, more than one 8 MiB
    // part, so the server has a multipart upload open when the client goes away. Then the full
    // upload works.
    let total_bytes = 24 * MIB;
    let full = pattern(total_bytes, 7);
    let mut s = TcpStream::connect(host_port()).await?;
    let head = request_head(&format!("Content-Length: {total_bytes}\r\n"), &token);
    s.write_all(head.as_bytes()).await?;
    s.write_all(&full[..12 * MIB]).await?;
    drop(s);
    tokio::time::sleep(Duration::from_secs(2)).await;
    match std::env::var("PDM_E2E_DATABASE_URL") {
        Ok(url) => {
            let pool = sqlx::PgPool::connect(&url).await?;
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM file_blobs WHERE sha256 = $1")
                .bind(sha_hex(&full))
                .fetch_one(&pool)
                .await?;
            assert_eq!(rows, 0, "a part upload must leave no blob row");
            println!("step 6: no file_blobs row for the full sha256 after the cut upload");
        }
        Err(_) => println!("step 6: database check skipped, PDM_E2E_DATABASE_URL is not set"),
    }
    let (s6, v6) = upload(&c, &token, full.clone()).await;
    assert_eq!(s6, StatusCode::OK, "{v6}");
    assert_eq!(v6["blob"]["sha256"].as_str(), Some(sha_hex(&full).as_str()));
    println!("step 6: full 24 MiB upload gives 200 with its sha256");
    Ok(())
}
