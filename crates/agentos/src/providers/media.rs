use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::providers::png;

#[derive(Debug, Clone)]
pub struct MediaRequest {
    pub prompt: String,
    pub negative_prompt: Option<String>,
    pub count: u8,
    pub width: u32,
    pub height: u32,
    pub seed: u64,
    pub variant: u8,
}

#[derive(Debug, Clone)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub width: u32,
    pub height: u32,
    pub cost_micros: i64,
    pub provider: String,
    pub model: String,
}

pub type ProgressSink = Arc<dyn Fn(u8, &str) + Send + Sync>;

#[async_trait]
pub trait Media: Send + Sync {
    async fn generate(
        &self,
        req: MediaRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<GeneratedImage>>;
    fn provider_name(&self) -> &'static str;
}

// ───────────────────────────────── fal ─────────────────────────────────────

pub struct Fal {
    client: reqwest::Client,
    cfg: Config,
}

impl Fal {
    pub fn new(cfg: Config) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .expect("http client");
        Self { client, cfg }
    }

    async fn poll(
        &self,
        status_url: &str,
        response_url: &str,
        progress: &ProgressSink,
    ) -> anyhow::Result<Value> {
        for tick in 0..180 {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let resp: Value = self
                .client
                .get(status_url)
                .header("Authorization", format!("Key {}", self.cfg.media.api_key))
                .send()
                .await?
                .json()
                .await
                .unwrap_or_else(|_| json!({}));
            let status = resp.get("status").and_then(|s| s.as_str()).unwrap_or("");
            progress(
                (tick * 100 / 60).min(95) as u8,
                &format!("provider:{status}"),
            );
            match status {
                "COMPLETED" => {
                    let out: Value = self
                        .client
                        .get(response_url)
                        .header("Authorization", format!("Key {}", self.cfg.media.api_key))
                        .send()
                        .await?
                        .json()
                        .await?;
                    return Ok(out);
                }
                "FAILED" | "ERROR" => anyhow::bail!("fal request failed: {resp}"),
                _ => continue,
            }
        }
        anyhow::bail!("fal request timed out")
    }
}

#[async_trait]
impl Media for Fal {
    async fn generate(
        &self,
        req: MediaRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<GeneratedImage>> {
        progress(5, "queued");
        let body = json!({
            "prompt": req.prompt,
            "negative_prompt": req.negative_prompt,
            "num_images": req.count,
            "image_size": { "width": req.width, "height": req.height },
            "seed": req.seed,
            "enable_safety_checker": true,
        });
        let resp: Value = self
            .client
            .post(format!(
                "{}/{}",
                self.cfg.media.base_url, self.cfg.media.model
            ))
            .header("Authorization", format!("Key {}", self.cfg.media.api_key))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let result = if resp.get("images").is_some() {
            progress(80, "generating");
            resp
        } else {
            let status_url = resp
                .get("status_url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("fal: no status_url in {resp}"))?
                .to_string();
            let response_url = resp
                .get("response_url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("fal: no response_url in {resp}"))?
                .to_string();
            progress(15, "queued");
            self.poll(&status_url, &response_url, &progress).await?
        };

        let mut out = Vec::new();
        let images = result
            .get("images")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for img in images {
            let Some(url) = img.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let bytes = self.client.get(url).send().await?.bytes().await?.to_vec();
            out.push(GeneratedImage {
                bytes,
                content_type: "image/jpeg".into(),
                width: img
                    .get("width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(req.width as u64) as u32,
                height: img
                    .get("height")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(req.height as u64) as u32,
                cost_micros: self.cfg.media.price_micros_per_image,
                provider: "fal".into(),
                model: self.cfg.media.model.clone(),
            });
        }
        progress(100, "done");
        Ok(out)
    }

    fn provider_name(&self) -> &'static str {
        "fal"
    }
}

// ─────────────────────────────── mock media ────────────────────────────────

pub struct MockMedia {
    cfg: Config,
}

impl MockMedia {
    pub fn new(cfg: Config) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Media for MockMedia {
    async fn generate(
        &self,
        req: MediaRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<GeneratedImage>> {
        let count = req.count.max(1);
        progress(8, "queued");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut out = Vec::new();
        for i in 0..count {
            let step = 15 + (i as u32 * 70 / count as u32);
            progress(step as u8, &format!("rendering variant {}", i + 1));
            tokio::time::sleep(Duration::from_millis(420)).await;
            let bytes = png::render_abstract(
                req.seed + i as u64 * 7919,
                req.variant.wrapping_add(i),
                req.width,
                req.height,
            );
            out.push(GeneratedImage {
                bytes,
                content_type: "image/png".into(),
                width: req.width,
                height: req.height,
                cost_micros: self.cfg.media.price_micros_per_image,
                provider: "mock".into(),
                model: "mock-abstract-v1".into(),
            });
        }
        progress(100, "done");
        Ok(out)
    }

    fn provider_name(&self) -> &'static str {
        "mock"
    }
}
