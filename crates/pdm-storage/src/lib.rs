//! PDM object storage: content-addressed blob storage with SHA-256 integrity.
//!
//! Supports local filesystem (dev) and S3/MinIO (production) backends.
//! Large file transfers use bounded buffers.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::{Bytes, BytesMut};
use futures::{StreamExt, TryStreamExt};
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as OsPath;
use object_store::{MultipartUpload, ObjectStore, PutPayload};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub mod vault_check;

#[derive(Error, Debug)]
pub enum StorageError {
    #[error("object store error: {0}")]
    ObjectStore(#[from] object_store::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("validation: {0}")]
    Validation(String),
}

/// Why [`BlobStore::put_stream_content_addressed`] stored nothing.
#[derive(Error, Debug)]
pub enum StreamPutError {
    /// The stream ended with no bytes.
    #[error("empty upload")]
    Empty,
    /// The stream had more bytes than the limit.
    #[error("the upload is larger than {limit} bytes")]
    TooLarge { limit: u64 },
    /// The stream failed, for example because the client went away.
    #[error("{0}")]
    Source(Box<dyn std::error::Error + Send + Sync>),
    /// The store failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// The bytes of one part of a streamed upload. S3 needs 5 MiB or more for each part but the last.
const STREAM_PART_BYTES: usize = 8 * 1024 * 1024;

/// The name of a streamed upload's temporary object starts with this text.
pub(crate) const UPLOAD_TEMP_PREFIX: &str = "upload-";

/// True for the name of a streamed upload's temporary object, with or without the `#<digits>`
/// suffix of a staged local part: `upload-` and 32 hex digits.
pub(crate) fn is_upload_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(UPLOAD_TEMP_PREFIX) else {
        return false;
    };
    let base = match rest.split_once('#') {
        Some((base, digits)) => {
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            base
        }
        None => rest,
    };
    base.len() == 32 && base.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Aborts the open multipart upload of a streamed upload that did not reach its end. A server
/// drops the request future when the client goes away, so no code after an `.await` runs then:
/// `Drop` spawns the abort.
struct UploadCleanup {
    /// The open multipart upload, until the end of the stream hands it to [`finish_upload`].
    upload: Option<Box<dyn MultipartUpload>>,
}

impl UploadCleanup {
    /// Abort the open upload, when there is one.
    async fn clean(&mut self) {
        if let Some(mut upload) = self.upload.take() {
            let _ = upload.abort().await;
        }
    }
}

impl Drop for UploadCleanup {
    fn drop(&mut self) {
        let Some(mut upload) = self.upload.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = upload.abort().await;
            });
        }
    }
}

/// The end of a streamed upload that used parts: send the last part, complete the upload to the
/// temporary object, then move the object to its key, or delete it when the key exists. It runs
/// in a task of its own, so a dropped request cannot stop it between these steps. On a failure
/// it aborts the upload and deletes the temporary object. A write block that starts before the
/// object is at its key is such a failure.
async fn finish_upload(
    inner: Arc<dyn ObjectStore>,
    gate: Arc<WriteGate>,
    mut upload: Box<dyn MultipartUpload>,
    last: Bytes,
    temp: OsPath,
    key: OsPath,
) -> Result<(), StreamPutError> {
    let completed: Result<(), StorageError> = async {
        gate.check()?;
        if !last.is_empty() {
            upload.put_part(PutPayload::from(last)).await?;
            gate.check()?;
        }
        upload.complete().await?;
        gate.check()
    }
    .await;
    if let Err(e) = completed {
        // `complete` can fail after the local backend renamed its staged file, and a write block
        // can start after `complete`, so the delete follows the abort.
        let _ = upload.abort().await;
        let _ = inner.delete(&temp).await;
        return Err(StreamPutError::Storage(e));
    }
    if inner.head(&key).await.is_ok() {
        let _ = inner.delete(&temp).await;
        return Ok(());
    }
    if let Err(e) = inner.rename(&temp, &key).await {
        let _ = inner.delete(&temp).await;
        return Err(store_error(e));
    }
    Ok(())
}

fn store_error(e: object_store::Error) -> StreamPutError {
    StreamPutError::Storage(StorageError::ObjectStore(e))
}

/// Backend configuration.
#[derive(Debug, Clone)]
pub enum Backend {
    Local(PathBuf),
    S3 {
        endpoint: Option<String>,
        bucket: String,
        region: String,
        access_key: Option<String>,
        secret_key: Option<String>,
    },
}

impl Backend {
    /// Build a backend from env vars. Local dir wins if PDM_STORAGE_LOCAL is set.
    pub fn from_env() -> Result<Self, StorageError> {
        if let Ok(local_dir) = std::env::var("PDM_STORAGE_LOCAL") {
            let dir = PathBuf::from(local_dir);
            std::fs::create_dir_all(&dir)?;
            return Ok(Self::Local(dir));
        }
        let endpoint = std::env::var("PDM_S3_ENDPOINT").ok();
        let bucket = std::env::var("PDM_S3_BUCKET")
            .map_err(|_| StorageError::Validation("PDM_S3_BUCKET not set".into()))?;
        let region = std::env::var("PDM_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
        let access_key = std::env::var("PDM_S3_ACCESS_KEY")
            .ok()
            .filter(|s| !s.is_empty());
        let secret_key = std::env::var("PDM_S3_SECRET_KEY")
            .ok()
            .filter(|s| !s.is_empty());
        Ok(Self::S3 {
            endpoint,
            bucket,
            region,
            access_key,
            secret_key,
        })
    }

    pub fn bucket_name(&self) -> &str {
        match self {
            Self::Local(p) => p.file_name().and_then(|s| s.to_str()).unwrap_or("local"),
            Self::S3 { bucket, .. } => bucket.as_str(),
        }
    }
}

/// Content-addressed blob store. Keys are the hex SHA-256 of the content.
///
/// Writes can be blocked ([`BlobStore::block_writes`]) when the vault folder fails its
/// validation ([`vault_check`]): reads keep working, but every store operation that writes
/// or removes a blob answers with the block's reason until [`BlobStore::allow_writes`].
pub struct BlobStore {
    inner: Arc<dyn ObjectStore>,
    /// Shared with the task that ends a streamed upload.
    gate: Arc<WriteGate>,
}

/// Whether the store accepts writes. See [`BlobStore::block_writes`].
#[derive(Debug, Default)]
struct WriteGate {
    /// When set, every write and delete is refused with the held reason.
    blocked: AtomicBool,
    /// Why writes are blocked.
    reason: Mutex<Option<String>>,
}

impl WriteGate {
    fn block(&self, reason: String) {
        if let Ok(mut held) = self.reason.lock() {
            *held = Some(reason);
        }
        self.blocked.store(true, Ordering::SeqCst);
    }

    fn allow(&self) {
        self.blocked.store(false, Ordering::SeqCst);
        if let Ok(mut held) = self.reason.lock() {
            *held = None;
        }
    }

    fn blocked_reason(&self) -> Option<String> {
        if !self.blocked.load(Ordering::SeqCst) {
            return None;
        }
        self.reason
            .lock()
            .ok()
            .and_then(|held| held.clone())
            .or_else(|| Some("the vault folder failed its validation".into()))
    }

    fn check(&self) -> Result<(), StorageError> {
        match self.blocked_reason() {
            Some(reason) => Err(StorageError::Validation(format!(
                "vault folder is not writable: {reason}"
            ))),
            None => Ok(()),
        }
    }
}

impl BlobStore {
    pub async fn create(backend: &Backend) -> Result<Self, StorageError> {
        let inner: Arc<dyn ObjectStore> = match backend {
            Backend::Local(path) => {
                let fs =
                    LocalFileSystem::new_with_prefix(path).map_err(StorageError::ObjectStore)?;
                Arc::new(fs)
            }
            Backend::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                let mut builder = AmazonS3Builder::new()
                    .with_bucket_name(bucket.clone())
                    .with_region(region.clone());
                if let Some(ep) = endpoint {
                    builder = builder.with_endpoint(ep.clone());
                }
                if let Some(ak) = access_key {
                    builder = builder.with_access_key_id(ak.clone());
                }
                if let Some(sk) = secret_key {
                    builder = builder.with_secret_access_key(sk.clone());
                }
                builder = builder.with_allow_http(true);
                let s3 = builder.build().map_err(StorageError::ObjectStore)?;
                Arc::new(s3)
            }
        };
        Ok(Self {
            inner,
            gate: Arc::new(WriteGate::default()),
        })
    }

    /// Block every write and delete, with `reason` as the error message. Used when the
    /// vault folder failed its validation (see [`vault_check::validate_vault_dir`]).
    pub fn block_writes(&self, reason: impl Into<String>) {
        self.gate.block(reason.into());
    }

    /// Lift a [`BlobStore::block_writes`] block (the folder passed re-validation).
    pub fn allow_writes(&self) {
        self.gate.allow();
    }

    /// The reason writes are blocked, when they are.
    pub fn writes_blocked_reason(&self) -> Option<String> {
        self.gate.blocked_reason()
    }

    /// The write gate: every store operation that writes or removes a blob goes through it.
    fn check_writes_allowed(&self) -> Result<(), StorageError> {
        self.gate.check()
    }

    fn key_for(sha: &str) -> OsPath {
        OsPath::from(sha)
    }

    /// Store bytes, keyed by their SHA-256. Returns (sha_hex, size). Dedups on existing key.
    ///
    /// When the key exists but the stored bytes do not hash to it, the corrupt
    /// object is replaced. A generation that is deterministic can then repair
    /// a tampered output without deleting any other key first.
    pub async fn put_content_addressed_repairing(
        &self,
        data: &[u8],
    ) -> Result<(String, u64), StorageError> {
        self.check_writes_allowed()?;
        let sha = hex::encode(sha256_bytes(data));
        if self.exists(&sha).await {
            match self.verify_by_sha(&sha).await {
                Ok(()) => return Ok((sha, data.len() as u64)),
                Err(StorageError::IntegrityMismatch { .. }) => {
                    self.delete(&sha).await?;
                }
                Err(StorageError::Validation(msg)) if msg.contains("blob not found") => {}
                Err(other) => return Err(other),
            }
        }
        self.inner
            .put(&Self::key_for(&sha), Bytes::from(data.to_vec()).into())
            .await
            .map_err(StorageError::ObjectStore)?;
        Ok((sha, data.len() as u64))
    }

    /// Store bytes, keyed by their SHA-256. Returns (sha_hex, size). Dedups on existing key.
    pub async fn put_content_addressed(&self, data: &[u8]) -> Result<(String, u64), StorageError> {
        self.check_writes_allowed()?;
        let sha = hex::encode(sha256_bytes(data));
        let path = Self::key_for(&sha);
        if self.inner.head(&path).await.is_ok() {
            return Ok((sha, data.len() as u64));
        }
        self.inner
            .put(&path, Bytes::from(data.to_vec()).into())
            .await
            .map_err(StorageError::ObjectStore)?;
        Ok((sha, data.len() as u64))
    }

    /// Store a stream of bytes, keyed by their SHA-256, without holding the whole object in memory.
    /// Returns (sha_hex, size). Dedups on existing key. Nothing is stored when the stream fails, is
    /// empty, has more than `limit` bytes, or is dropped part way. Nothing is stored either when
    /// writes are blocked while the stream arrives ([`BlobStore::block_writes`]).
    pub async fn put_stream_content_addressed<S, E>(
        &self,
        mut stream: S,
        limit: u64,
    ) -> Result<(String, u64), StreamPutError>
    where
        S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.check_writes_allowed().map_err(StreamPutError::Storage)?;
        let temp = OsPath::from(format!(
            "{UPLOAD_TEMP_PREFIX}{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut guard = UploadCleanup { upload: None };
        let result = self
            .write_stream(&mut stream, limit, &temp, &mut guard)
            .await;
        if result.is_err() {
            guard.clean().await;
        }
        result
    }

    /// The work of [`BlobStore::put_stream_content_addressed`]. A failure before the end of the
    /// stream returns to the caller, which aborts the upload through `guard`. The end of an upload
    /// with parts runs in [`finish_upload`], which cleans up after itself.
    async fn write_stream<S, E>(
        &self,
        stream: &mut S,
        limit: u64,
        temp: &OsPath,
        guard: &mut UploadCleanup,
    ) -> Result<(String, u64), StreamPutError>
    where
        S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        let mut buffer = BytesMut::new();
        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(e) => return Err(StreamPutError::Source(e.into())),
            };
            size += chunk.len() as u64;
            if size > limit {
                return Err(StreamPutError::TooLarge { limit });
            }
            hasher.update(&chunk);
            buffer.extend_from_slice(&chunk);
            while buffer.len() >= STREAM_PART_BYTES {
                // The upload can take minutes, so the gate is checked again before each write.
                self.check_writes_allowed()?;
                if guard.upload.is_none() {
                    guard.upload = Some(
                        self.inner
                            .put_multipart(temp)
                            .await
                            .map_err(store_error)?,
                    );
                }
                let part = buffer.split_to(STREAM_PART_BYTES).freeze();
                if let Some(upload) = guard.upload.as_mut() {
                    upload
                        .put_part(PutPayload::from(part))
                        .await
                        .map_err(store_error)?;
                }
            }
        }
        if size == 0 {
            return Err(StreamPutError::Empty);
        }
        let sha = hex::encode(hasher.finalize());
        let key = Self::key_for(&sha);

        let Some(upload) = guard.upload.take() else {
            // The whole upload fit in the buffer: the same write as put_content_addressed.
            self.check_writes_allowed()?;
            if self.inner.head(&key).await.is_err() {
                self.inner
                    .put(&key, PutPayload::from(buffer.freeze()))
                    .await
                    .map_err(store_error)?;
            }
            return Ok((sha, size));
        };
        let finish = finish_upload(
            Arc::clone(&self.inner),
            Arc::clone(&self.gate),
            upload,
            buffer.split().freeze(),
            temp.clone(),
            key,
        );
        match tokio::spawn(finish).await {
            Ok(Ok(())) => Ok((sha, size)),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(StreamPutError::Storage(StorageError::Validation(format!(
                "the upload task failed: {e}"
            )))),
        }
    }

    /// Store a file without retaining the whole object in memory.
    pub async fn put_file_content_addressed(
        &self,
        source: &Path,
    ) -> Result<(String, u64), StorageError> {
        self.check_writes_allowed()?;
        const PART_BYTES: usize = 8 * 1024 * 1024;
        let mut file = tokio::fs::File::open(source).await?;
        let mut buffer = vec![0; PART_BYTES];
        let mut hasher = Sha256::new();
        let mut size = 0;
        loop {
            let count = file.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            size += count as u64;
        }
        let sha = hex::encode(hasher.finalize_reset());
        let key = Self::key_for(&sha);
        if self.inner.head(&key).await.is_ok() {
            return Ok((sha, size));
        }

        file.seek(SeekFrom::Start(0)).await?;
        if size <= PART_BYTES as u64 {
            let data = &mut buffer[..size as usize];
            file.read_exact(data).await?;
            if hex::encode(Sha256::digest(&*data)) != sha {
                return Err(StorageError::Validation(
                    "source file changed during upload".into(),
                ));
            }
            self.inner
                .put(&key, Bytes::copy_from_slice(data).into())
                .await?;
            return Ok((sha, size));
        }

        let mut upload = self.inner.put_multipart(&key).await?;
        let result = async {
            let mut remaining = size;
            while remaining > 0 {
                let count = remaining.min(PART_BYTES as u64) as usize;
                let part = &mut buffer[..count];
                file.read_exact(part).await?;
                hasher.update(&*part);
                upload.put_part(Bytes::copy_from_slice(part).into()).await?;
                remaining -= count as u64;
            }
            if hex::encode(hasher.finalize()) != sha {
                return Err(StorageError::Validation(
                    "source file changed during upload".into(),
                ));
            }
            upload.complete().await?;
            Ok((sha, size))
        }
        .await;
        if result.is_err() {
            let _ = upload.abort().await;
        }
        result
    }

    /// Download an object into a file using bounded buffers.
    pub async fn download_by_sha(&self, sha: &str, dest: &Path) -> Result<(), StorageError> {
        let mut chunks = self.inner.get(&Self::key_for(sha)).await?.into_stream();
        let mut file = tokio::fs::File::create(dest).await?;
        while let Some(chunk) = chunks.try_next().await? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(())
    }

    /// Read object bytes by SHA-256 hex.
    pub async fn get_by_sha(&self, sha: &str) -> Result<Vec<u8>, StorageError> {
        let path = Self::key_for(sha);
        let result = self
            .inner
            .get(&path)
            .await
            .map_err(StorageError::ObjectStore)?;
        let data = result
            .into_stream()
            .try_fold(Vec::new(), |mut acc, chunk| async move {
                acc.extend_from_slice(&chunk);
                Ok(acc)
            })
            .await
            .map_err(|e| match e {
                object_store::Error::NotFound { .. } => {
                    StorageError::Validation(format!("blob not found: {sha}"))
                }
                _ => StorageError::ObjectStore(e),
            })?;
        Ok(data)
    }

    /// Open an object by SHA-256 hex for a read in chunks. The object is opened here, so a missing
    /// object gives the same error as [`BlobStore::get_by_sha`]. The stream reads the bytes when it is
    /// polled, so the caller holds one chunk at a time.
    pub async fn open_by_sha(&self, sha: &str) -> Result<BlobRead, StorageError> {
        let result = self
            .inner
            .get(&Self::key_for(sha))
            .await
            .map_err(StorageError::ObjectStore)?;
        Ok(BlobRead {
            size: result.meta.size,
            stream: result.into_stream(),
        })
    }

    /// Read object bytes by SHA-256 and verify them in one pass: returns the
    /// bytes when they hash to `sha`, `IntegrityMismatch` when they do not.
    /// One read serves both the integrity check and the payload.
    pub async fn get_verified_by_sha(&self, sha: &str) -> Result<Vec<u8>, StorageError> {
        let data = self.get_by_sha(sha).await?;
        let actual = hex::encode(sha256_bytes(&data));
        if actual != sha {
            return Err(StorageError::IntegrityMismatch {
                expected: sha.to_string(),
                actual,
            });
        }
        Ok(data)
    }

    /// Verify stored bytes match the expected SHA-256.
    pub async fn verify_by_sha(&self, expected_sha: &str) -> Result<(), StorageError> {
        self.get_verified_by_sha(expected_sha).await?;
        Ok(())
    }

    /// Delete an object (GC of unreferenced blobs).
    pub async fn delete(&self, sha: &str) -> Result<(), StorageError> {
        self.check_writes_allowed()?;
        self.inner
            .delete(&Self::key_for(sha))
            .await
            .map_err(StorageError::ObjectStore)?;
        Ok(())
    }

    /// Existence check.
    pub async fn exists(&self, sha: &str) -> bool {
        self.inner.head(&Self::key_for(sha)).await.is_ok()
    }
}

/// A stored object opened for a read: its size, and its bytes as a stream that reads the object
/// as it is polled.
pub struct BlobRead {
    /// The size of the object in bytes.
    pub size: u64,
    /// The bytes of the object, in the order of the object.
    pub stream: futures::stream::BoxStream<'static, Result<Bytes, object_store::Error>>,
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&result);
    arr
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_backend(dir: &str) -> std::io::Result<Backend> {
        let p = std::path::PathBuf::from(dir);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p)?;
        Ok(Backend::Local(p))
    }

    #[tokio::test]
    async fn put_and_get_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let backend = local_backend("/tmp/pdm-test-storage")?;
        let store = BlobStore::create(&backend).await?;
        let data = b"hello world";
        let (sha, size) = store.put_content_addressed(data).await?;
        assert_eq!(size, 11);
        assert_eq!(sha.len(), 64);
        let got = store.get_by_sha(&sha).await?;
        assert_eq!(got, data);
        let _ = std::fs::remove_dir_all("/tmp/pdm-test-storage");
        Ok(())
    }

    #[tokio::test]
    async fn file_transfer_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let blob_dir = dir.join("blobs");
        tokio::fs::create_dir_all(&blob_dir).await?;
        let store = BlobStore::create(&Backend::Local(blob_dir)).await?;
        let source = dir.join("source");
        let dest = dir.join("download");

        for data in [vec![42; 128], vec![37; 8 * 1024 * 1024 + 123]] {
            tokio::fs::write(&source, &data).await?;
            let expected = (hex::encode(sha256_bytes(&data)), data.len() as u64);
            let result = store.put_file_content_addressed(&source).await?;
            assert_eq!(result, expected);
            assert_eq!(store.put_file_content_addressed(&source).await?, expected);
            store.download_by_sha(&result.0, &dest).await?;
            assert_eq!(tokio::fs::read(&dest).await?, data);
        }

        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn dedup_same_content() -> Result<(), Box<dyn std::error::Error>> {
        let backend = local_backend("/tmp/pdm-test-dedup")?;
        let store = BlobStore::create(&backend).await?;
        let data = b"dedup test";
        let (sha1, _) = store.put_content_addressed(data).await?;
        let (sha2, _) = store.put_content_addressed(data).await?;
        assert_eq!(sha1, sha2);
        let _ = std::fs::remove_dir_all("/tmp/pdm-test-dedup");
        Ok(())
    }

    #[tokio::test]
    async fn verify_integrity_ok_and_fail() -> Result<(), Box<dyn std::error::Error>> {
        let backend = local_backend("/tmp/pdm-test-verify")?;
        let store = BlobStore::create(&backend).await?;
        let (sha, _) = store.put_content_addressed(b"integrity test").await?;
        store.verify_by_sha(&sha).await?;
        let got = store.get_by_sha(&sha).await?;
        let actual = hex::encode(sha256_bytes(&got));
        assert_eq!(actual, sha, "stored bytes must match declared sha");
        let _ = std::fs::remove_dir_all("/tmp/pdm-test-verify");
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::expect_used)]
    async fn blocked_writes_refuse_puts_and_deletes_but_reads_work() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("pdm-test-gate-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await?;
        let store = BlobStore::create(&Backend::Local(dir.clone())).await?;
        let (sha, _) = store.put_content_addressed(b"before the block").await?;

        store.block_writes("the folder failed its validation");
        assert_eq!(
            store.writes_blocked_reason().as_deref(),
            Some("the folder failed its validation")
        );
        let err = store
            .put_content_addressed(b"after the block")
            .await
            .expect_err("a blocked store must refuse writes");
        assert!(err.to_string().contains("failed its validation"), "{err}");
        let err = store.delete(&sha).await.expect_err("a blocked store must refuse deletes");
        assert!(err.to_string().contains("failed its validation"), "{err}");
        // Reads are untouched by the gate.
        assert_eq!(store.get_by_sha(&sha).await?, b"before the block");
        assert!(store.exists(&sha).await);

        store.allow_writes();
        assert_eq!(store.writes_blocked_reason(), None);
        let (sha2, _) = store.put_content_addressed(b"after the lift").await?;
        assert_eq!(store.get_by_sha(&sha2).await?, b"after the lift");

        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    const MIB: usize = 1024 * 1024;

    fn store_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(uuid::Uuid::new_v4().to_string())
    }

    async fn new_store(dir: &Path) -> Result<BlobStore, Box<dyn std::error::Error>> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(BlobStore::create(&Backend::Local(dir.to_path_buf())).await?)
    }

    /// The names in the store folder.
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

    fn chunks_of(data: &[u8], size: usize) -> Vec<Result<Bytes, std::io::Error>> {
        data.chunks(size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect()
    }

    fn sha_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    #[tokio::test]
    async fn stream_put_whole_upload() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(20 * MIB + 123);
        let want = (sha_hex(&data), data.len() as u64);
        let got = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&data, 64 * 1024)), u64::MAX)
            .await?;
        assert_eq!(got, want);
        assert_eq!(store.get_by_sha(&want.0).await?, data);
        store.verify_by_sha(&want.0).await?;
        assert_eq!(entries(&dir), vec![want.0.clone()]);
        let again = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&data, 64 * 1024)), u64::MAX)
            .await?;
        assert_eq!(again, want);
        assert_eq!(entries(&dir), vec![want.0.clone()]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_small_upload() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(1000);
        let streamed = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&data, 334)), u64::MAX)
            .await?;
        assert_eq!(streamed, store.put_content_addressed(&data).await?);
        assert_eq!(entries(&dir), vec![sha_hex(&data)]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_answers_the_hash_of_what_arrived() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let first = pattern(9 * MIB);
        let mut second = first.clone();
        second[4_000_000] ^= 0xff;
        let (sha_first, _) = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&first, MIB)), u64::MAX)
            .await?;
        let (sha_second, _) = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&second, MIB)), u64::MAX)
            .await?;
        assert_ne!(sha_first, sha_second);
        assert_eq!(sha_first, sha_hex(&first));
        assert_eq!(sha_second, sha_hex(&second));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_stops_part_way() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(12 * MIB);
        let mut items = chunks_of(&data, MIB);
        items.push(Err(std::io::Error::other("client went away")));
        let res = store
            .put_stream_content_addressed(futures::stream::iter(items), u64::MAX)
            .await;
        assert!(matches!(res, Err(StreamPutError::Source(_))), "{res:?}");
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_over_the_limit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let limit = (10 * MIB) as u64;
        let too_big = pattern(10 * MIB + 1);
        let res = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&too_big, MIB)), limit)
            .await;
        assert!(matches!(res, Err(StreamPutError::TooLarge { limit: l }) if l == limit), "{res:?}");
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));

        let exact = pattern(10 * MIB);
        let (sha, size) = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&exact, MIB)), limit)
            .await?;
        assert_eq!((sha.clone(), size), (sha_hex(&exact), exact.len() as u64));
        assert_eq!(entries(&dir), vec![sha]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_empty() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let none: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        let res = store
            .put_stream_content_addressed(futures::stream::iter(none), u64::MAX)
            .await;
        assert!(matches!(res, Err(StreamPutError::Empty)), "{res:?}");
        let one_empty = vec![Ok::<Bytes, std::io::Error>(Bytes::new())];
        let res = store
            .put_stream_content_addressed(futures::stream::iter(one_empty), u64::MAX)
            .await;
        assert!(matches!(res, Err(StreamPutError::Empty)), "{res:?}");
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_put_dropped_part_way() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(12 * MIB);
        let body = futures::stream::iter(chunks_of(&data, MIB))
            .chain(futures::stream::pending());
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            store.put_stream_content_addressed(body, u64::MAX),
        )
        .await;
        assert!(res.is_err(), "the put must not finish");
        let mut empty = false;
        for _ in 0..100 {
            if entries(&dir).is_empty() {
                empty = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(empty, "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    /// Wait until the store folder holds no temporary name, 5 s at most. The cleanup and the end
    /// of an upload run in tasks of their own.
    async fn settled(dir: &Path) -> Vec<String> {
        for _ in 0..100 {
            let names = entries(dir);
            if !names.iter().any(|n| n.starts_with(UPLOAD_TEMP_PREFIX)) {
                return names;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        entries(dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_put_dropped_near_the_end() -> Result<(), Box<dyn std::error::Error>> {
        // A stream that ends, dropped after different times: before, during and after the end
        // task. Each time the folder holds nothing or the blob, never a temporary name.
        let data = pattern(20 * MIB);
        let sha = sha_hex(&data);
        for millis in [0u64, 1, 2, 5, 10, 20, 50, 100] {
            let dir = store_dir();
            let store = new_store(&dir).await?;
            let body = futures::stream::iter(chunks_of(&data, MIB));
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(millis),
                store.put_stream_content_addressed(body, u64::MAX),
            )
            .await;
            let names = settled(&dir).await;
            assert!(
                names.is_empty() || names == vec![sha.clone()],
                "{millis} ms: {names:?}"
            );
            tokio::fs::remove_dir_all(&dir).await?;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_put_temporary_names_match_the_vault_check() -> Result<(), Box<dyn std::error::Error>> {
        // While an upload waits after 12 MiB, the folder holds its staged part file. The vault
        // check's rule must know that name.
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(12 * MIB);
        let body = futures::stream::iter(chunks_of(&data, MIB)).chain(futures::stream::pending());
        // Boxed, so that `drop(put)` below drops the upload itself.
        let mut put = Box::pin(store.put_stream_content_addressed(body, u64::MAX));
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut put => Vec::new(),
                names = async {
                    loop {
                        let names = entries(&dir);
                        if !names.is_empty() {
                            return names;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                } => names,
            }
        })
        .await?;
        assert!(!seen.is_empty(), "no staged file while the upload waited");
        for name in &seen {
            assert!(is_upload_temp_name(name), "{name}");
            assert!(name.contains('#'), "a staged part file: {name}");
        }
        drop(put);
        let names = settled(&dir).await;
        assert!(names.is_empty(), "{names:?}");
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_blocked_writes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        store.block_writes("test");
        let data = pattern(1000);
        let res = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(&data, 334)), u64::MAX)
            .await;
        assert!(matches!(res, Err(StreamPutError::Storage(_))), "{res:?}");
        assert!(entries(&dir).is_empty(), "{:?}", entries(&dir));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    /// Send `data` in chunks of `size` bytes and block the store before chunk `block_at`
    /// arrives. With `block_at` equal to the number of chunks, the block starts when the stream
    /// ends. The put must refuse, leave nothing in the folder, and work again after the block.
    async fn blocked_part_way(
        data: &[u8],
        size: usize,
        block_at: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let mut chunks = chunks_of(data, size).into_iter();
        let mut sent = 0;
        let body = futures::stream::poll_fn(|_| {
            if sent == block_at {
                store.block_writes("blocked part way");
            }
            sent += 1;
            std::task::Poll::Ready(chunks.next())
        });
        let res = store.put_stream_content_addressed(body, u64::MAX).await;
        assert!(
            matches!(&res, Err(StreamPutError::Storage(e)) if e.to_string().contains("blocked part way")),
            "block at chunk {block_at}: {res:?}"
        );
        assert!(entries(&dir).is_empty(), "block at chunk {block_at}: {:?}", entries(&dir));
        if size >= STREAM_PART_BYTES {
            // Each chunk is a part, so the put stops at the block and reads no more of the stream.
            assert_eq!(sent, block_at + 1, "block at chunk {block_at}");
        }

        store.allow_writes();
        let (sha, _) = store
            .put_stream_content_addressed(futures::stream::iter(chunks_of(data, size)), u64::MAX)
            .await?;
        assert_eq!(entries(&dir), vec![sha]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_put_blocked_part_way() -> Result<(), Box<dyn std::error::Error>> {
        // Three whole parts: the block starts before the second one, and at the end of the stream.
        blocked_part_way(&pattern(24 * MIB), 8 * MIB, 1).await?;
        blocked_part_way(&pattern(24 * MIB), 8 * MIB, 3).await?;
        // The bytes after the block are fewer than a part, so only the end of the upload writes.
        blocked_part_way(&pattern(8 * MIB + 2), 4 * MIB, 2).await?;
        // An upload that fits in the buffer.
        blocked_part_way(&pattern(1000), 334, 1).await?;
        blocked_part_way(&pattern(1000), 334, 3).await?;
        Ok(())
    }

    /// A multipart upload that records its calls and blocks the gate at one of them.
    #[derive(Debug)]
    struct BlockingUpload {
        upload: Box<dyn MultipartUpload>,
        gate: Arc<WriteGate>,
        block_at: &'static str,
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl BlockingUpload {
        fn called(&self, call: &'static str) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
            if call == self.block_at {
                self.gate.block("blocked at the end".into());
            }
        }
    }

    #[async_trait::async_trait]
    impl MultipartUpload for BlockingUpload {
        fn put_part(&mut self, data: PutPayload) -> object_store::UploadPart {
            self.called("part");
            self.upload.put_part(data)
        }

        async fn complete(&mut self) -> object_store::Result<object_store::PutResult> {
            let done = self.upload.complete().await;
            self.called("complete");
            done
        }

        async fn abort(&mut self) -> object_store::Result<()> {
            self.called("abort");
            self.upload.abort().await
        }
    }

    #[tokio::test]
    async fn stream_put_blocked_while_it_ends() -> Result<(), Box<dyn std::error::Error>> {
        // The block starts before the last part, during it, or between `complete` and the move to
        // the key. The end stops at the next step and cleans up.
        for (block_at, want) in [
            ("start", vec!["abort"]),
            ("part", vec!["part", "abort"]),
            ("complete", vec!["part", "complete", "abort"]),
        ] {
            let dir = store_dir();
            let store = new_store(&dir).await?;
            let temp = OsPath::from(format!("{UPLOAD_TEMP_PREFIX}{}", "a".repeat(32)));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let upload = Box::new(BlockingUpload {
                upload: store.inner.put_multipart(&temp).await?,
                gate: Arc::clone(&store.gate),
                block_at,
                calls: Arc::clone(&calls),
            });
            if block_at == "start" {
                store.block_writes("blocked at the end");
            }
            let data = Bytes::from(pattern(1000));
            let key = BlobStore::key_for(&sha_hex(&data));
            let res = finish_upload(
                Arc::clone(&store.inner),
                Arc::clone(&store.gate),
                upload,
                data,
                temp,
                key,
            )
            .await;
            assert!(
                matches!(&res, Err(StreamPutError::Storage(e)) if e.to_string().contains("blocked at the end")),
                "{block_at}: {res:?}"
            );
            assert_eq!(calls.lock().map(|c| c.clone()).unwrap_or_default(), want, "{block_at}");
            assert!(entries(&dir).is_empty(), "{block_at}: {:?}", entries(&dir));
            tokio::fs::remove_dir_all(&dir).await?;
        }
        Ok(())
    }

    #[test]
    fn upload_temp_names() {
        let id = "a".repeat(32);
        assert!(is_upload_temp_name(&format!("upload-{id}")));
        assert!(is_upload_temp_name(&format!("upload-{id}#1")));
        assert!(is_upload_temp_name(&format!("upload-{id}#12")));
        assert!(!is_upload_temp_name(&"a".repeat(64)));
        assert!(!is_upload_temp_name(&format!("upload-{}", "a".repeat(31))));
        assert!(!is_upload_temp_name(&format!("upload-{id}#")));
        assert!(!is_upload_temp_name(&format!("upload-{id}#a")));
        assert!(!is_upload_temp_name(&format!("upload-{id}x")));
    }

    /// The number of open file descriptors of this process that point at `path`.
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
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            last = open_fds_to(path);
        }
        last
    }

    /// Read every chunk of an opened blob into one buffer.
    async fn read_all(read: BlobRead) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut got = Vec::new();
        let mut stream = read.stream;
        while let Some(chunk) = stream.try_next().await? {
            got.extend_from_slice(&chunk);
        }
        Ok(got)
    }

    #[tokio::test]
    async fn open_by_sha_reads_the_whole_object() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(20 * MIB + 7);
        let (sha, _) = store.put_content_addressed(&data).await?;
        let read = store.open_by_sha(&sha).await?;
        assert_eq!(read.size, data.len() as u64);
        let mut stream = read.stream;
        let mut got = Vec::new();
        while let Some(chunk) = stream.try_next().await? {
            assert!(chunk.len() <= MIB, "chunk of {} bytes", chunk.len());
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got, data);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn open_by_sha_missing_gives_the_get_by_sha_error() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let sha = "a".repeat(64);
        let open_err = match store.open_by_sha(&sha).await {
            Ok(_) => return Err("open_by_sha must fail on a missing object".into()),
            Err(e) => e,
        };
        let get_err = match store.get_by_sha(&sha).await {
            Ok(_) => return Err("get_by_sha must fail on a missing object".into()),
            Err(e) => e,
        };
        assert_eq!(open_err.to_string(), get_err.to_string());
        assert!(
            matches!(open_err, StorageError::ObjectStore(object_store::Error::NotFound { .. })),
            "{open_err}"
        );
        assert!(
            matches!(get_err, StorageError::ObjectStore(object_store::Error::NotFound { .. })),
            "{get_err}"
        );
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn open_by_sha_dropped_part_way_closes_the_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(20 * MIB);
        let (sha, _) = store.put_content_addressed(&data).await?;
        let path = std::fs::canonicalize(dir.join(&sha))?;
        for _ in 0..5 {
            let mut read = store.open_by_sha(&sha).await?;
            for _ in 0..3 {
                assert!(matches!(read.stream.next().await, Some(Ok(_))));
            }
            assert!(open_fds_to(&path) >= 1, "the open stream holds the file");
            drop(read);
            assert_eq!(fds_settle_to_zero(&path).await, 0);
        }
        let got = read_all(store.open_by_sha(&sha).await?).await?;
        assert_eq!(got, data);
        assert_eq!(entries(&dir), vec![sha.clone()]);
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn open_by_sha_reads_while_writes_are_blocked() -> Result<(), Box<dyn std::error::Error>> {
        let dir = store_dir();
        let store = new_store(&dir).await?;
        let data = pattern(MIB + 3);
        let (sha, _) = store.put_content_addressed(&data).await?;
        store.block_writes("test");
        let got = read_all(store.open_by_sha(&sha).await?).await?;
        assert_eq!(got, data);
        store.allow_writes();
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }
}
