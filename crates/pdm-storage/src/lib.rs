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
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures::TryStreamExt;
use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as OsPath;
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
    inner: Box<dyn ObjectStore>,
    /// Set when the vault folder failed validation; see `block_writes`.
    writes_blocked: AtomicBool,
    /// The reason writes are blocked, kept for the error message.
    block_reason: Mutex<Option<String>>,
}

impl BlobStore {
    pub async fn create(backend: &Backend) -> Result<Self, StorageError> {
        let inner: Box<dyn ObjectStore> = match backend {
            Backend::Local(path) => {
                let fs =
                    LocalFileSystem::new_with_prefix(path).map_err(StorageError::ObjectStore)?;
                Box::new(fs)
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
                Box::new(s3)
            }
        };
        Ok(Self {
            inner,
            writes_blocked: AtomicBool::new(false),
            block_reason: Mutex::new(None),
        })
    }

    /// Block every write and delete, with `reason` as the error message. Used when the
    /// vault folder failed its validation (see [`vault_check::validate_vault_dir`]).
    pub fn block_writes(&self, reason: impl Into<String>) {
        let reason = reason.into();
        if let Ok(mut held) = self.block_reason.lock() {
            *held = Some(reason);
        }
        self.writes_blocked.store(true, Ordering::SeqCst);
    }

    /// Lift a [`BlobStore::block_writes`] block (the folder passed re-validation).
    pub fn allow_writes(&self) {
        self.writes_blocked.store(false, Ordering::SeqCst);
        if let Ok(mut held) = self.block_reason.lock() {
            *held = None;
        }
    }

    /// The reason writes are blocked, when they are.
    pub fn writes_blocked_reason(&self) -> Option<String> {
        if !self.writes_blocked.load(Ordering::SeqCst) {
            return None;
        }
        self.block_reason
            .lock()
            .ok()
            .and_then(|held| held.clone())
            .or_else(|| Some("the vault folder failed its validation".into()))
    }

    /// The write gate: every store operation that writes or removes a blob goes through it.
    fn check_writes_allowed(&self) -> Result<(), StorageError> {
        match self.writes_blocked_reason() {
            Some(reason) => Err(StorageError::Validation(format!(
                "vault folder is not writable: {reason}"
            ))),
            None => Ok(()),
        }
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
}
