//! Streamed upload for `PUT /blobs`: the bytes go to the blob store as they arrive.

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header::CONTENT_LENGTH};
use axum::response::{IntoResponse, Response};
use pdm_core::PdmError;
use pdm_storage::{BlobStore, StreamPutError};

use crate::error::AppError;

/// The text axum sends when a body is larger than the limit (its `LengthLimitError` rejection).
const TOO_LARGE: &str = "Failed to buffer the request body: length limit exceeded";

/// Store the body of `PUT /blobs` as it arrives. Returns the sha and the size, or the answer to
/// send (boxed, because a `Response` is large). The answers are the ones the route gave when
/// axum read the whole body first:
/// - more than `limit` bytes (by the `content-length` header, or as they arrive): 413 with axum's text;
/// - a body that fails part way: 400 with axum's text;
/// - an empty body: the `Validation` error "empty upload";
/// - a store error: the `Storage` error.
pub(crate) async fn store_upload(
    store: &BlobStore,
    headers: &HeaderMap,
    body: Body,
    limit: u64,
) -> Result<(String, u64), Box<Response>> {
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > limit) {
        return Err(Box::new((StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE).into_response()));
    }
    let stream = Box::pin(body.into_data_stream());
    let answer = match store.put_stream_content_addressed(stream, limit).await {
        Ok(stored) => return Ok(stored),
        Err(StreamPutError::TooLarge { .. }) => {
            (StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE).into_response()
        }
        Err(StreamPutError::Source(e)) => (
            StatusCode::BAD_REQUEST,
            format!("Failed to buffer the request body: {e}"),
        )
            .into_response(),
        Err(StreamPutError::Empty) => {
            AppError(PdmError::Validation("empty upload".into())).into_response()
        }
        Err(StreamPutError::Storage(e)) => {
            AppError(PdmError::Storage(e.to_string())).into_response()
        }
    };
    Err(Box::new(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::DefaultBodyLimit;
    use axum::http::{HeaderValue, Request};
    use axum::routing::put;
    use bytes::Bytes;
    use pdm_storage::Backend;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    type TestResult = Result<(), Box<dyn Error>>;

    const MIB: usize = 1024 * 1024;

    fn store_dir() -> PathBuf {
        std::env::temp_dir().join(uuid::Uuid::new_v4().to_string())
    }

    async fn new_store(dir: &Path) -> Result<BlobStore, Box<dyn Error>> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(BlobStore::create(&Backend::Local(dir.to_path_buf())).await?)
    }

    fn entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|listing| {
                listing
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn sha_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn chunks_of(data: &[u8], size: usize) -> Vec<Result<Bytes, std::io::Error>> {
        data.chunks(size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect()
    }

    fn body_of(data: &[u8], size: usize) -> Body {
        Body::from_stream(futures::stream::iter(chunks_of(data, size)))
    }

    /// Status, content type and text of a response.
    async fn read_answer(
        resp: Response,
    ) -> Result<(StatusCode, Option<HeaderValue>, String), Box<dyn Error>> {
        let status = resp.status();
        let content_type = resp.headers().get(axum::http::header::CONTENT_TYPE).cloned();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        Ok((status, content_type, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// The answer axum gives a `Bytes` body route with the given limit.
    async fn axum_answer(
        limit: usize,
        body: Body,
    ) -> Result<(StatusCode, Option<HeaderValue>, String), Box<dyn Error>> {
        let app = Router::new()
            .route("/", put(|b: Bytes| async move { b.len().to_string() }))
            .layer(DefaultBodyLimit::max(limit));
        let req = Request::builder().method("PUT").uri("/").body(body)?;
        let resp = app.oneshot(req).await?;
        read_answer(resp).await
    }

    #[tokio::test]
    async fn whole_body_is_stored() -> TestResult {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(9 * MIB + 5);
        let Ok(stored) = store_upload(&store, &HeaderMap::new(), body_of(&data, 64 * 1024), 1 << 30).await
        else {
            return Err("a whole body was refused".into());
        };
        assert_eq!(stored, (sha_hex(&data), data.len() as u64));
        assert_eq!(entries(&dir), vec![sha_hex(&data)]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn over_the_limit_answers_as_axum_did() -> TestResult {
        let data = pattern(1001);
        let want = axum_answer(1000, body_of(&data, 334)).await?;
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let Err(resp) = store_upload(&store, &HeaderMap::new(), body_of(&data, 334), 1000).await
        else {
            return Err("an oversize body was stored".into());
        };
        assert_eq!(read_answer(*resp).await?, want);
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn content_length_over_the_limit_answers_at_once() -> TestResult {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("5000"));
        let body = Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>());
        let res = tokio::time::timeout(
            Duration::from_secs(1),
            store_upload(&store, &headers, body, 1000),
        )
        .await?;
        let Err(resp) = res else {
            return Err("a declared oversize body was read".into());
        };
        let (status, _, text) = read_answer(*resp).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(text, TOO_LARGE);
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn body_that_fails_part_way_answers_as_axum_did() -> TestResult {
        let stream = || {
            futures::stream::iter(vec![
                Ok::<Bytes, std::io::Error>(Bytes::from(pattern(MIB))),
                Err(std::io::Error::other("client went away")),
            ])
        };
        let want = axum_answer(usize::MAX / 2, Body::from_stream(stream())).await?;
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let Err(resp) = store_upload(&store, &HeaderMap::new(), Body::from_stream(stream()), u64::MAX).await
        else {
            return Err("a failed body was stored".into());
        };
        assert_eq!(read_answer(*resp).await?, want);
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn empty_body_is_refused() -> TestResult {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let Err(resp) = store_upload(&store, &HeaderMap::new(), Body::empty(), 1 << 30).await else {
            return Err("an empty body was stored".into());
        };
        let (status, _, text) = read_answer(*resp).await?;
        // PdmError::Validation maps to 422 (pdm-core status_code).
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(text.contains("empty upload"), "{text}");
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }
}
