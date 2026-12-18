use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path as ObjectPath;
use object_store::signer::Signer;
use object_store::{ObjectStore, PutPayload};

use crate::config::S3Config;

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()>;
    async fn get(&self, key: &str) -> anyhow::Result<Vec<u8>>;
    /// Remove a blob. A missing object is success (deleting twice is idempotent).
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
    fn backend(&self) -> &'static str;

    /// A time-limited, read-only URL that something without the deployment's credentials can
    /// fetch — the vendor-upload seam (`docs/HARNESS_RUNTIME_CONTRACT.md` §2.6).
    ///
    /// A model provider takes a URL for media input and never inline bytes, so the runtime
    /// has to hand it one. `None` means this backend cannot mint one (the local filesystem
    /// driver cannot, and there is nothing honest to invent): the caller falls back to the
    /// runtime's own signed artifact URL, which is what a deployment without S3 already uses.
    async fn presigned_get(&self, _key: &str, _ttl: Duration) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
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

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        match tokio::fs::remove_file(self.root.join(key)).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn backend(&self) -> &'static str {
        "filesystem"
    }
}

/// S3 driver. Points at MinIO locally, at real S3 in prod — same code, same env shape.
pub struct S3Store {
    store: Arc<dyn ObjectStore>,
    /// The same bucket, signed for the endpoint a third party can reach. A presigned URL is
    /// only as reachable as the host it was signed for, so a deployment whose S3 sits on a
    /// private network (`S3_ENDPOINT=http://floci:4566` inside compose) signs with
    /// `S3_PUBLIC_ENDPOINT` instead — the host a model provider can actually fetch.
    signer: Option<AmazonS3>,
}

fn s3_client(endpoint: &str, cfg: &S3Config) -> anyhow::Result<AmazonS3> {
    Ok(AmazonS3Builder::new()
        .with_bucket_name(&cfg.bucket)
        .with_endpoint(endpoint)
        .with_region(&cfg.region)
        .with_access_key_id(&cfg.access_key)
        .with_secret_access_key(&cfg.secret_key)
        .with_allow_http(true)
        .with_virtual_hosted_style_request(false)
        .build()?)
}

impl S3Store {
    pub fn new(cfg: &S3Config) -> anyhow::Result<Self> {
        let endpoint = cfg
            .endpoint
            .clone()
            .ok_or_else(|| anyhow::anyhow!("S3_ENDPOINT not set"))?;
        // Signing is local crypto over the configured credentials; the public endpoint only
        // changes the host in the URL, which is why it can be swapped without a second client.
        let sign_endpoint = cfg
            .public_endpoint
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| endpoint.clone());
        let store = s3_client(&endpoint, cfg)?;
        let signer = s3_client(&sign_endpoint, cfg)?;
        Ok(Self {
            store: Arc::new(store),
            signer: Some(signer),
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

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        match self.store.delete(&ObjectPath::from(key)).await {
            Ok(()) => Ok(()),
            Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn backend(&self) -> &'static str {
        "s3"
    }

    async fn presigned_get(&self, key: &str, ttl: Duration) -> anyhow::Result<Option<String>> {
        let Some(signer) = &self.signer else {
            return Ok(None);
        };
        let url = signer
            .signed_url(reqwest::Method::GET, &ObjectPath::from(key), ttl)
            .await?;
        Ok(Some(url.to_string()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s3(public_endpoint: Option<&str>) -> S3Config {
        S3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            public_endpoint: public_endpoint.map(String::from),
            bucket: "media".into(),
            access_key: "access".into(),
            secret_key: "secret".into(),
            region: "us-east-1".into(),
        }
    }

    /// The filesystem driver cannot mint a URL, and says so instead of inventing one: the
    /// caller then hands the vendor the runtime's own signed artifact URL.
    #[tokio::test]
    async fn a_filesystem_store_cannot_presign() {
        let dir = std::env::temp_dir().join(format!("harness-blobs-{}", uuid::Uuid::new_v4()));
        let store = FsStore::new(dir).expect("fs store");
        assert_eq!(store.backend(), "filesystem");
        assert!(store
            .presigned_get("apps/x/1.png", Duration::from_secs(60))
            .await
            .expect("no error")
            .is_none());
    }

    /// Signing is local crypto, so a presigned URL can be asserted without a bucket. This is
    /// the seam a model provider fetches: the deployment's bytes, read-only, expiring.
    #[tokio::test]
    async fn an_s3_store_presigns_a_read_only_url_for_the_public_host() {
        let store = S3Store::new(&s3(Some("https://cdn.example"))).expect("s3 store");
        let url = store
            .presigned_get(
                "apps/a/users/u/attachments/1.png",
                Duration::from_secs(3_600),
            )
            .await
            .expect("signed")
            .expect("a url");
        // the host a third party can reach, the bucket, the key, and a SigV4 signature
        assert!(
            url.starts_with("https://cdn.example/media/apps/a/"),
            "{url}"
        );
        assert!(url.contains("X-Amz-Signature="), "{url}");
        assert!(url.contains("X-Amz-Expires=3600"), "{url}");
        assert!(!url.contains("secret"), "{url}");

        // with no public endpoint the bucket signs as itself, which is the local/MinIO case
        let store = S3Store::new(&s3(None)).expect("s3 store");
        let url = store
            .presigned_get("k.png", Duration::from_secs(60))
            .await
            .expect("signed")
            .expect("a url");
        assert!(
            url.starts_with("http://127.0.0.1:9000/media/k.png"),
            "{url}"
        );
    }
}
