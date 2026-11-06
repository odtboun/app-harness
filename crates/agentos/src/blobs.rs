use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, PutPayload};

use crate::config::S3Config;

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()>;
    async fn get(&self, key: &str) -> anyhow::Result<Vec<u8>>;
    fn backend(&self) -> &'static str;
}

/// Local filesystem driver — zero-infra fallback for the sandbox.
pub struct FsStore {
    root: PathBuf,
}

impl FsStore {
    pub fn new(root: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }
}

#[async_trait]
impl BlobStore for FsStore {
    async fn put(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        let path = self.root.join(key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, bytes).await?;
        Ok(())
    }

    async fn get(&self, key: &str) -> anyhow::Result<Vec<u8>> {
        Ok(tokio::fs::read(self.root.join(key)).await?)
    }

    fn backend(&self) -> &'static str {
        "filesystem"
    }
}

/// S3 driver. Points at MinIO locally, at real S3 in prod — same code, same env shape.
pub struct S3Store {
    store: Arc<dyn ObjectStore>,
}

impl S3Store {
    pub fn new(cfg: &S3Config) -> anyhow::Result<Self> {
        let endpoint = cfg
            .endpoint
            .clone()
            .ok_or_else(|| anyhow::anyhow!("S3_ENDPOINT not set"))?;
        let store = AmazonS3Builder::new()
            .with_bucket_name(&cfg.bucket)
            .with_endpoint(&endpoint)
            .with_region(&cfg.region)
            .with_access_key_id(&cfg.access_key)
            .with_secret_access_key(&cfg.secret_key)
            .with_allow_http(true)
            .with_virtual_hosted_style_request(false)
            .build()?;
        Ok(Self {
            store: Arc::new(store),
        })
    }
}

#[async_trait]
impl BlobStore for S3Store {
    async fn put(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        self.store
            .put(&ObjectPath::from(key), PutPayload::from(bytes))
            .await?;
        Ok(())
    }

    async fn get(&self, key: &str) -> anyhow::Result<Vec<u8>> {
        let result = self.store.get(&ObjectPath::from(key)).await?;
        Ok(result.bytes().await?.to_vec())
    }

    fn backend(&self) -> &'static str {
        "s3"
    }
}

/// Preferred: S3-compatible endpoint (MinIO locally, S3 in prod).
/// Fallback: local disk, so the sandbox never dies because a dev service is down.
pub async fn build(cfg: &crate::config::Config) -> Arc<dyn BlobStore> {
    if cfg.s3.endpoint.is_some() {
        match S3Store::new(&cfg.s3) {
            Ok(store) => {
                // probe: a bad endpoint/bucket should degrade, not crash the API
                match store.put("_healthcheck/probe.txt", b"ok".to_vec()).await {
                    Ok(()) => {
                        tracing::info!(bucket = %cfg.s3.bucket, "blob store: s3");
                        return Arc::new(store);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "s3 probe failed, falling back to filesystem");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "s3 init failed, falling back to filesystem"),
        }
    }
    let root = PathBuf::from(&cfg.data_dir).join("artifacts");
    match FsStore::new(root) {
        Ok(store) => {
            tracing::info!("blob store: filesystem");
            Arc::new(store)
        }
        Err(err) => panic!("cannot initialise any blob store: {err}"),
    }
}
