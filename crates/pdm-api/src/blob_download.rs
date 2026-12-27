//! Streamed downloads: a route sends a stored blob as the store reads it, so the server holds one
//! chunk of the file at a time.

use axum::body::Body;
use pdm_core::PdmError;
use pdm_storage::BlobStore;

use crate::error::AppError;

/// Open the stored blob `sha` for a response body. Returns its size (for `content-length`) and the
/// body. The blob is opened before the route builds its answer, so a missing blob gives the same
/// `Storage` error (502) as a read of the whole blob did. If the store fails after the answer has
/// started, the server ends the connection before the last byte, and the client sees a short body.
pub(crate) async fn stored_body(store: &BlobStore, sha: &str) -> Result<(u64, Body), AppError> {
    let read = store
        .open_by_sha(sha)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    Ok((read.size, Body::from_stream(read.stream)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use pdm_storage::Backend;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    type TestResult = Result<(), Box<dyn Error>>;

    /// Status, sorted headers and body of an answer.
    type Parts = (StatusCode, Vec<(String, String)>, Vec<u8>);

    const MIB: usize = 1024 * 1024;

    fn store_dir() -> PathBuf {
        std::env::temp_dir().join(uuid::Uuid::new_v4().to_string())
    }

    async fn new_store(dir: &Path) -> Result<BlobStore, Box<dyn Error>> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(BlobStore::create(&Backend::Local(dir.to_path_buf())).await?)
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn sha_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    /// The number of open file descriptors of this process that point at `path`. 0 when
    /// `/proc/self/fd` cannot be read.
    fn open_fds_to(path: &Path) -> usize {
        let Ok(listing) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        listing
            .flatten()
            .filter(|e| std::fs::read_link(e.path()).is_ok_and(|target| target == path))
            .count()
    }

    /// Poll `open_fds_to` for 5 s. Return 0 as soon as no file descriptor is open to `path`,
    /// else the last count.
    async fn fds_settle_to_zero(path: &Path) -> usize {
        let mut last = open_fds_to(path);
        for _ in 0..250 {
            if last == 0 {
                return 0;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            last = open_fds_to(path);
        }
        last
    }

    /// The answer the route gave before the streamed download: the whole blob in one `Vec`.
    async fn old_answer(store: &BlobStore, sha: &str) -> Response {
        match store.get_by_sha(sha).await {
            Err(e) => AppError(PdmError::Storage(e.to_string())).into_response(),
            Ok(data) => axum::http::Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .header("content-length", data.len().to_string())
                .header("content-digest", format!("sha-256={sha}"))
                .body(Body::from(data))
                .expect("response"),
        }
    }

    /// The answer the route gives now: the blob streamed by `stored_body`.
    async fn new_answer(store: &BlobStore, sha: &str) -> Response {
        match stored_body(store, sha).await {
            Err(e) => e.into_response(),
            Ok((size, body)) => axum::http::Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .header("content-length", size.to_string())
                .header("content-digest", format!("sha-256={sha}"))
                .body(body)
                .expect("response"),
        }
    }

    /// Read an answer into its status, its headers (sorted) and its body.
    async fn answer_parts(resp: Response) -> Result<Parts, Box<dyn Error>> {
        let status = resp.status();
        let mut headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        headers.sort();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await?.to_vec();
        Ok((status, headers, body))
    }

    /// The request bytes for one `GET` or `HEAD` of `/b`, closing the connection after the answer.
    fn request_bytes(method: &str) -> String {
        format!("{method} /b HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
    }

    /// Serve the blob `sha` from `store` at `GET /b` and `HEAD /b`, through the streamed answer.
    async fn serve(store: Arc<BlobStore>, sha: String) -> Result<SocketAddr, Box<dyn Error>> {
        let app = Router::new().route(
            "/b",
            get(move || {
                let store = store.clone();
                let sha = sha.clone();
                async move { new_answer(&store, &sha).await }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(address)
    }

    /// Send one request over a raw connection. Return the head (lowercased) and the body bytes.
    async fn raw_request(addr: SocketAddr, method: &str) -> Result<(String, Vec<u8>), Box<dyn Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(request_bytes(method).as_bytes()).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("the answer has no end of head")?
            + 4;
        let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
        Ok((head, raw[end..].to_vec()))
    }

    /// Read from `stream` until `want` bytes have arrived.
    async fn read_at_least(stream: &mut TcpStream, want: usize) -> Result<(), Box<dyn Error>> {
        let mut seen = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        while seen < want {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err("the server closed the connection early".into());
            }
            seen += n;
        }
        Ok(())
    }

    #[tokio::test]
    async fn answer_is_the_same_as_the_whole_read() -> TestResult {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(9 * MIB + 5);
        let (sha, _) = store.put_content_addressed(&data).await?;
        let old = answer_parts(old_answer(&store, &sha).await).await?;
        let new = answer_parts(new_answer(&store, &sha).await).await?;
        assert_eq!(old, new);
        assert_eq!(sha_hex(&new.2), sha);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn missing_blob_answer_is_the_same() -> TestResult {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let sha = "b".repeat(64);
        let old = answer_parts(old_answer(&store, &sha).await).await?;
        let new = answer_parts(new_answer(&store, &sha).await).await?;
        assert_eq!(old.0, StatusCode::BAD_GATEWAY);
        assert_eq!(old.0, new.0);
        assert_eq!(old.1, new.1);
        assert_eq!(old.2, new.2);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn wire_answer_has_the_length_and_no_chunked_encoding() -> TestResult {
        let dir = store_dir();
        let store = Arc::new(new_store(&dir).await?);
        let data = pattern(9 * MIB + 5);
        let (sha, _) = store.put_content_addressed(&data).await?;
        let addr = serve(store.clone(), sha.clone()).await?;

        let (head, body) = raw_request(addr, "GET").await?;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains(&format!("content-length: {}\r\n", data.len())), "{head}");
        assert!(!head.contains("transfer-encoding"), "{head}");
        assert!(head.contains(&format!("content-digest: sha-256={sha}\r\n")), "{head}");
        assert!(head.contains("content-type: application/octet-stream\r\n"), "{head}");
        assert_eq!(body, data);

        let (head, body) = raw_request(addr, "HEAD").await?;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains(&format!("content-length: {}\r\n", data.len())), "{head}");
        assert!(head.contains(&format!("content-digest: sha-256={sha}\r\n")), "{head}");
        assert!(body.is_empty(), "a HEAD answer has no body");

        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn client_that_stops_part_way() -> TestResult {
        let dir = store_dir();
        let store = Arc::new(new_store(&dir).await?);
        let data = pattern(20 * MIB);
        let (sha, _) = store.put_content_addressed(&data).await?;
        let path = std::fs::canonicalize(dir.join(&sha))?;
        let addr = serve(store.clone(), sha.clone()).await?;

        for _ in 0..5 {
            // A small receive buffer keeps the server from sending the whole object into the
            // socket buffers before the client stops.
            let socket = tokio::net::TcpSocket::new_v4()?;
            socket.set_recv_buffer_size(64 * 1024)?;
            let mut stream = socket.connect(addr).await?;
            stream.write_all(request_bytes("GET").as_bytes()).await?;
            read_at_least(&mut stream, MIB).await?;
            assert!(open_fds_to(&path) >= 1, "the download holds the file while it runs");
            drop(stream);
            assert_eq!(fds_settle_to_zero(&path).await, 0, "a dropped download keeps the file open");
        }

        let (head, body) = raw_request(addr, "GET").await?;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert_eq!(body, data);

        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }
}
