//! Media providers — generation, transcription and speech.
//!
//! Text providers answer text; binary out is a **separate provider class**, called from
//! a workflow step so it inherits durability and exactly-once accounting
//! (`MEDIA.md` §6). The trait is deliberately capabilities-first: a caller asks what the
//! configured provider can do and fails closed with `media_unsupported` *before* any
//! spend, rather than discovering it halfway through a run.
//!
//! The mock produces **real files** — PNG, RIFF/WAVE, GIF89a — because the offline suite
//! asserts formats (`MEDIA.md` §10.6). The Fal adapter speaks the queue API
//! (`https://queue.fal.run/{model}`) and takes every model id from config: an invented
//! default would 404 in production and look like a runtime bug.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::attachment::Attachment;
use crate::config::Config;
use crate::providers::{gif, png, wav};
use crate::AppError;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("media_unsupported: {0}")]
    Unsupported(String),
    #[error("media_invalid: {0}")]
    Invalid(String),
    #[error("media_too_large: {0}")]
    TooLarge(String),
    #[error("media_provider_error: {0}")]
    Provider(String),
}

/// Map a provider failure onto the typed error codes in MEDIA.md §9. Anything that is
/// not a `MediaError` is a provider failure — the network, a 5xx, a bad payload.
pub fn to_app_error(err: anyhow::Error) -> AppError {
    match err.downcast::<MediaError>() {
        Ok(MediaError::Unsupported(message)) => AppError::media_unsupported(message),
        Ok(MediaError::Invalid(message)) => AppError::media_invalid(message),
        Ok(MediaError::TooLarge(message)) => AppError::media_too_large(message),
        Ok(MediaError::Provider(message)) => AppError::media_provider_error(message),
        Err(other) => AppError::media_provider_error(other.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaCapabilities {
    pub image: bool,
    pub video: bool,
    pub transcribe: bool,
    pub speech: bool,
}

impl MediaCapabilities {
    pub const fn all() -> Self {
        Self {
            image: true,
            video: true,
            transcribe: true,
            speech: true,
        }
    }

    pub const fn none() -> Self {
        Self {
            image: false,
            video: false,
            transcribe: false,
            speech: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub prompt: String,
    pub negative_prompt: Option<String>,
    pub count: u8,
    pub width: u32,
    pub height: u32,
    pub seed: u64,
    pub variant: u8,
    /// img2img / "edit the photo I just made" — an attachment, never raw bytes.
    pub reference: Option<Attachment>,
}

#[derive(Debug, Clone)]
pub struct VideoRequest {
    pub prompt: String,
    pub duration_sec: u32,
    /// `16:9` | `9:16` | `1:1`
    pub aspect: String,
    /// image-to-video
    pub reference: Option<Attachment>,
}

#[derive(Debug, Clone)]
pub struct SpeechRequest {
    pub text: String,
    pub voice: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Transcription {
    pub text: String,
    pub duration_ms: i64,
    pub provider: String,
    pub model: String,
    pub cost_micros: i64,
}

/// A media result is an attachment plus provenance and cost, so it can be fed straight
/// back in as input to the next turn (`MEDIA.md` §6).
#[derive(Debug, Clone)]
pub struct MediaResult {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub modality: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<i64>,
    pub provider: String,
    pub model: String,
    pub cost_micros: i64,
    pub prompt: String,
}

pub type ProgressSink = Arc<dyn Fn(u8, &str) + Send + Sync>;

/// For calls that have no progress to report (transcription, speech).
fn silent_sink() -> ProgressSink {
    Arc::new(|_: u8, _: &str| {})
}

#[async_trait]
pub trait Media: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn capabilities(&self) -> MediaCapabilities;
    async fn generate_image(
        &self,
        req: ImageRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<MediaResult>>;
    async fn generate_video(
        &self,
        req: VideoRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<MediaResult>;
    async fn transcribe(&self, attachment: &Attachment) -> anyhow::Result<Transcription>;
    async fn speak(&self, req: SpeechRequest) -> anyhow::Result<MediaResult>;
}

// ───────────────────────────────── fal ─────────────────────────────────────

pub struct Fal {
    client: reqwest::Client,
    cfg: Config,
}

fn content_type_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    for (ext, mime) in [
        (".png", "image/png"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".webp", "image/webp"),
        (".gif", "image/gif"),
        (".mp4", "video/mp4"),
        (".webm", "video/webm"),
        (".wav", "audio/wav"),
        (".mp3", "audio/mpeg"),
    ] {
        if path.ends_with(ext) {
            return mime.to_string();
        }
    }
    "application/octet-stream".to_string()
}

impl Fal {
    pub fn new(cfg: Config) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .expect("http client");
        Self { client, cfg }
    }

    /// A model id that is not configured is not a bug in the caller's request — it is a
    /// modality this deployment cannot do. Fails closed, before any HTTP call.
    fn model(&self, model: &str, capability: &str) -> anyhow::Result<String> {
        if model.trim().is_empty() {
            return Err(MediaError::Unsupported(format!(
                "{capability} is not configured for provider 'fal'; set the model id in config"
            ))
            .into());
        }
        if self.cfg.media.api_key.trim().is_empty() {
            return Err(MediaError::Provider("fal: FAL_KEY is not set".into()).into());
        }
        Ok(model.to_string())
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
                "FAILED" | "ERROR" => {
                    return Err(MediaError::Provider(format!("fal request failed: {resp}")).into())
                }
                _ => continue,
            }
        }
        Err(MediaError::Provider("fal request timed out".into()).into())
    }

    /// Submit one job to `{base_url}/{model}` and return the resolved response body.
    /// Fal answers synchronously for some models (`sync_mode`) and with a queue ticket
    /// for others; both paths are handled here so each operation reads the same.
    async fn run(
        &self,
        model: &str,
        body: Value,
        progress: &ProgressSink,
    ) -> anyhow::Result<Value> {
        let url = format!("{}/{}", self.cfg.media.base_url, model);
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Key {}", self.cfg.media.api_key))
            .json(&body)
            .send()
            .await?;
        let resp: Value = resp.error_for_status()?.json().await?;
        if resp.get("status_url").is_none() {
            return Ok(resp);
        }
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
        self.poll(&status_url, &response_url, progress).await
    }

    async fn download(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        Ok(self.client.get(url).send().await?.bytes().await?.to_vec())
    }

    /// Fal takes a URL for media *input*; it does not accept inline bytes. An
    /// attachment therefore has to be reachable — which it is, through the signed
    /// artifact URL the runtime hands out.
    fn reference_url(reference: &Attachment, capability: &str) -> anyhow::Result<String> {
        reference.url.clone().ok_or_else(|| {
            MediaError::Invalid(format!(
                "{capability} needs a fetchable attachment url; {} has none",
                reference.id
            ))
            .into()
        })
    }
}

#[async_trait]
impl Media for Fal {
    fn provider_name(&self) -> &'static str {
        "fal"
    }

    fn capabilities(&self) -> MediaCapabilities {
        MediaCapabilities {
            image: !self.cfg.media.model.trim().is_empty(),
            video: !self.cfg.media.video_model.trim().is_empty(),
            transcribe: !self.cfg.media.stt_model.trim().is_empty(),
            speech: !self.cfg.media.tts_model.trim().is_empty(),
        }
    }

    async fn generate_image(
        &self,
        req: ImageRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<MediaResult>> {
        let model = self.model(&self.cfg.media.model, "image generation")?;
        progress(5, "queued");
        let mut body = json!({
            "prompt": req.prompt,
            "negative_prompt": req.negative_prompt,
            "num_images": req.count,
            "image_size": { "width": req.width, "height": req.height },
            "seed": req.seed,
            "enable_safety_checker": true,
        });
        if let Some(reference) = &req.reference {
            body["image_url"] = json!(Self::reference_url(reference, "img2img")?);
        }
        let result = self.run(&model, body, &progress).await?;

        let mut out = Vec::new();
        for img in result
            .get("images")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let Some(url) = img.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            out.push(MediaResult {
                bytes: self.download(url).await?,
                content_type: content_type_from_url(url),
                modality: "image".into(),
                width: img
                    .get("width")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
                    .or(Some(req.width)),
                height: img
                    .get("height")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
                    .or(Some(req.height)),
                duration_ms: None,
                provider: "fal".into(),
                model: model.clone(),
                cost_micros: self.cfg.media.price_micros_per_image,
                prompt: req.prompt.clone(),
            });
        }
        if out.is_empty() {
            return Err(MediaError::Provider("fal returned no images".into()).into());
        }
        progress(100, "done");
        Ok(out)
    }

    async fn generate_video(
        &self,
        req: VideoRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<MediaResult> {
        let model = self.model(&self.cfg.media.video_model, "video generation")?;
        progress(5, "queued");
        let mut body = json!({
            "prompt": req.prompt,
            "duration": req.duration_sec,
            "aspect_ratio": req.aspect,
        });
        if let Some(reference) = &req.reference {
            body["image_url"] = json!(Self::reference_url(reference, "image-to-video")?);
        }
        let result = self.run(&model, body, &progress).await?;
        let url = result
            .pointer("/video/url")
            .or_else(|| result.pointer("/output/url"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MediaError::Provider(format!("fal: no video url in {result}")))?;
        let bytes = self.download(url).await?;
        progress(100, "done");
        Ok(MediaResult {
            bytes,
            content_type: content_type_from_url(url),
            modality: "video".into(),
            width: None,
            height: None,
            duration_ms: Some(i64::from(req.duration_sec) * 1000),
            provider: "fal".into(),
            model: model.clone(),
            cost_micros: self.cfg.media.price_micros_per_second
                * i64::from(req.duration_sec.max(1)),
            prompt: req.prompt,
        })
    }

    async fn transcribe(&self, attachment: &Attachment) -> anyhow::Result<Transcription> {
        let model = self.model(&self.cfg.media.stt_model, "transcription")?;
        let audio_url = Self::reference_url(attachment, "transcription")?;
        let result = self
            .run(
                &model,
                json!({ "audio_url": audio_url, "task": "transcribe", "diarize": false }),
                &silent_sink(),
            )
            .await?;
        let text = result
            .get("text")
            .or_else(|| result.get("transcription"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MediaError::Provider(format!("fal: no transcript in {result}")))?
            .to_string();
        let duration_ms = attachment.duration_ms.unwrap_or(0).max(0);
        Ok(Transcription {
            text,
            duration_ms,
            provider: "fal".into(),
            model,
            cost_micros: (self.cfg.media.price_micros_per_minute * duration_ms) / 60_000,
        })
    }

    async fn speak(&self, req: SpeechRequest) -> anyhow::Result<MediaResult> {
        let model = self.model(&self.cfg.media.tts_model, "speech synthesis")?;
        let chars = req.text.chars().count() as i64;
        let mut body = json!({ "text": req.text, "output_format": "wav" });
        if let Some(voice) = &req.voice {
            body["voice"] = json!(voice);
        }
        let result = self.run(&model, body, &silent_sink()).await?;
        let url = result
            .pointer("/audio/url")
            .or_else(|| result.get("audio_url"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MediaError::Provider(format!("fal: no audio url in {result}")))?;
        let bytes = self.download(url).await?;
        let content_type = content_type_from_url(url);
        Ok(MediaResult {
            duration_ms: crate::providers::wav::duration_ms(&bytes),
            bytes,
            content_type,
            modality: "audio".into(),
            width: None,
            height: None,
            provider: "fal".into(),
            model,
            cost_micros: (self.cfg.media.price_micros_per_kchar * chars) / 1000,
            prompt: req.text,
        })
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
    fn provider_name(&self) -> &'static str {
        "mock"
    }

    /// Everything, because the mock has no model ids to be missing. Capability gating
    /// is still exercised: callers branch on this, not on the provider name.
    fn capabilities(&self) -> MediaCapabilities {
        MediaCapabilities::all()
    }

    async fn generate_image(
        &self,
        req: ImageRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<Vec<MediaResult>> {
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
            out.push(MediaResult {
                bytes,
                content_type: "image/png".into(),
                modality: "image".into(),
                width: Some(req.width),
                height: Some(req.height),
                duration_ms: None,
                provider: "mock".into(),
                model: "mock-abstract-v1".into(),
                cost_micros: self.cfg.media.price_micros_per_image,
                prompt: req.prompt.clone(),
            });
        }
        progress(100, "done");
        Ok(out)
    }

    /// A GIF89a, because a "video" the suite can only check the size of is a promise,
    /// not a file. No audio track: generated clips are silent in v1 (MEDIA.md §11).
    async fn generate_video(
        &self,
        req: VideoRequest,
        progress: ProgressSink,
    ) -> anyhow::Result<MediaResult> {
        progress(10, "queued");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (width, height) = match req.aspect.as_str() {
            "9:16" => (192u32, 320u32),
            "1:1" => (256, 256),
            _ => (320, 192),
        };
        progress(40, "rendering clip");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let seed = crate::prompt::estimate_tokens(&req.prompt) as u64;
        let rgb = png::render_abstract_rgb(seed, 1, width, height);
        let bytes = gif::encode_single_frame(width, height, &rgb);
        progress(100, "done");
        Ok(MediaResult {
            bytes,
            content_type: "image/gif".into(),
            modality: "video".into(),
            width: Some(width),
            height: Some(height),
            duration_ms: Some(i64::from(req.duration_sec.max(1)) * 1000),
            provider: "mock".into(),
            model: "mock-clip-gif-v1".into(),
            cost_micros: self.cfg.media.price_micros_per_second
                * i64::from(req.duration_sec.max(1)),
            prompt: req.prompt,
        })
    }

    async fn transcribe(&self, attachment: &Attachment) -> anyhow::Result<Transcription> {
        if attachment.modality != "audio" {
            return Err(MediaError::Invalid(format!(
                "transcribe needs an audio attachment, got {}",
                attachment.modality
            ))
            .into());
        }
        // Deterministic from the attachment, so a replayed run and a fresh run agree —
        // and the suite can assert the transcript reached the model and the output.
        let duration_ms = attachment
            .duration_ms
            .or_else(|| attachment.data.as_deref().and_then(wav::duration_ms))
            .unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(Transcription {
            text: format!(
                "Mock transcript: the speaker says the parcel arrived on the wrong day and \
                 wants a replacement. [{} ms of audio]",
                duration_ms
            ),
            duration_ms,
            provider: "mock".into(),
            model: "mock-stt-v1".into(),
            cost_micros: (self.cfg.media.price_micros_per_minute * duration_ms) / 60_000,
        })
    }

    async fn speak(&self, req: SpeechRequest) -> anyhow::Result<MediaResult> {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let bytes = wav::tone_for_text(&req.text, 8000);
        let duration_ms = wav::duration_ms(&bytes);
        Ok(MediaResult {
            bytes,
            content_type: "audio/wav".into(),
            modality: "audio".into(),
            width: None,
            height: None,
            duration_ms,
            provider: "mock".into(),
            model: "mock-tts-v1".into(),
            cost_micros: (self.cfg.media.price_micros_per_kchar * req.text.chars().count() as i64)
                / 1000,
            prompt: req.text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn mock() -> MockMedia {
        MockMedia::new(crate::config::test_config())
    }

    fn image_request() -> ImageRequest {
        ImageRequest {
            prompt: "a watercolour cat".into(),
            negative_prompt: None,
            count: 2,
            width: 64,
            height: 48,
            seed: 42,
            variant: 1,
            reference: None,
        }
    }

    fn audio_attachment() -> Attachment {
        let bytes = wav::encode_pcm16_mono(&vec![0i16; 4000], 8000);
        let mut attachment = Attachment::new(Uuid::new_v4(), "audio", "audio/wav");
        attachment.bytes = Some(bytes.len() as i64);
        attachment.duration_ms = Some(500);
        attachment.data = Some(bytes);
        attachment
    }

    #[tokio::test]
    async fn the_mock_emits_a_decodable_png() {
        let images = mock()
            .generate_image(image_request(), Arc::new(|_, _| {}))
            .await
            .unwrap();
        assert_eq!(images.len(), 2);
        for image in &images {
            assert_eq!(image.content_type, "image/png");
            assert_eq!(png::dimensions(&image.bytes), Some((64, 48)));
            assert!(image.cost_micros > 0);
            assert_eq!(image.provider, "mock");
        }
    }

    #[tokio::test]
    async fn the_mock_emits_a_real_riff_wave() {
        let audio = mock()
            .speak(SpeechRequest {
                text: "hello there, this is a reply".into(),
                voice: None,
            })
            .await
            .unwrap();
        assert_eq!(&audio.bytes[0..4], b"RIFF");
        assert_eq!(&audio.bytes[8..12], b"WAVE");
        assert!(audio.duration_ms.unwrap() >= 300);
        assert!(audio.cost_micros > 0);
    }

    #[tokio::test]
    async fn the_mock_emits_a_playable_gif() {
        let video = mock()
            .generate_video(
                VideoRequest {
                    prompt: "a slow pan across a desert arch".into(),
                    duration_sec: 2,
                    aspect: "16:9".into(),
                    reference: None,
                },
                Arc::new(|_, _| {}),
            )
            .await
            .unwrap();
        assert_eq!(&video.bytes[0..6], b"GIF89a");
        assert_eq!(video.modality, "video");
        assert_eq!(video.duration_ms, Some(2000));
        // 40,000 µ$ per second, from the prices in MEDIA.md §8
        assert_eq!(video.cost_micros, 80_000);
    }

    #[tokio::test]
    async fn the_mock_transcript_is_deterministic_and_names_the_audio() {
        let attachment = audio_attachment();
        let first = mock().transcribe(&attachment).await.unwrap();
        let second = mock().transcribe(&attachment).await.unwrap();
        assert_eq!(first.text, second.text);
        assert!(first.text.starts_with("Mock transcript:"));
        assert!(first.text.contains("500 ms"));
        assert_eq!(first.duration_ms, 500);
    }

    #[tokio::test]
    async fn transcribing_a_non_audio_attachment_is_media_invalid() {
        let mut attachment = Attachment::new(Uuid::new_v4(), "image", "image/png");
        attachment.data = Some(png::render_abstract(1, 0, 8, 8));
        let err = mock().transcribe(&attachment).await.unwrap_err();
        let mapped = to_app_error(err);
        assert_eq!(mapped.code(), "media_invalid");
    }

    #[test]
    fn an_unconfigured_fal_model_fails_closed_without_a_request() {
        let mut cfg = crate::config::test_config();
        cfg.media.provider = "fal".into();
        cfg.media.api_key = "key".into();
        cfg.media.video_model = String::new();
        let fal = Fal::new(cfg.clone());
        assert!(!fal.capabilities().video);
        assert!(fal.capabilities().image);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = runtime
            .block_on(fal.generate_video(
                VideoRequest {
                    prompt: "x".into(),
                    duration_sec: 1,
                    aspect: "16:9".into(),
                    reference: None,
                },
                Arc::new(|_, _| {}),
            ))
            .unwrap_err();
        assert_eq!(to_app_error(err).code(), "media_unsupported");

        // …and with a model id but no key, nothing is even attempted
        let mut keyless = cfg;
        keyless.media.api_key = String::new();
        keyless.media.tts_model = "test-model-never-called".into();
        let err = runtime
            .block_on(Fal::new(keyless).speak(SpeechRequest {
                text: "x".into(),
                voice: None,
            }))
            .unwrap_err();
        assert_eq!(to_app_error(err).code(), "media_provider_error");
    }
}
