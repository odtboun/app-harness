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
use crate::providers::binding::{BindingInputs, ModelBinding};
use crate::providers::{gif, png, wav};
use crate::AppError;

/// First poll interval for a queued job. Short enough that a 3-second image job is not
/// padded by the poll, and the backoff below makes it irrelevant for a long clip.
const POLL_FIRST_INTERVAL_MS: u64 = 250;
/// Longest gap between two status reads: 4 requests/second would be noise for a vendor and
/// buys nothing on a job measured in minutes.
const POLL_MAX_INTERVAL_MS: u64 = 1_000;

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

/// Text-provider errors: a failed LLM call gets `provider_error` (502), not the media
/// code — a customer's bad OpenRouter key must not read as a media provider fault.
pub fn llm_to_app_error(err: anyhow::Error) -> AppError {
    match err.downcast::<MediaError>() {
        Ok(MediaError::Unsupported(message)) => AppError::media_unsupported(message),
        Ok(MediaError::Invalid(message)) => AppError::media_invalid(message),
        Ok(MediaError::TooLarge(message)) => AppError::media_too_large(message),
        Ok(MediaError::Provider(message)) => AppError::provider_error(message),
        Err(other) => AppError::provider_error(other.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaCapabilities {
    pub image: bool,
    pub video: bool,
    /// video → text. The route that lets a chat workflow understand a clip
    /// (MEDIA.md §5, §6) — without it a video attachment has no way into the run.
    pub video_understanding: bool,
    pub transcribe: bool,
    pub speech: bool,
}

impl MediaCapabilities {
    pub const fn all() -> Self {
        Self {
            image: true,
            video: true,
            video_understanding: true,
            transcribe: true,
            speech: true,
        }
    }

    pub const fn none() -> Self {
        Self {
            image: false,
            video: false,
            video_understanding: false,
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
    /// A still makes this image-to-video; a clip makes it video-to-video
    /// (`MEDIA.md` §6 — the provider needs `reference.url` for both).
    pub reference: Option<Attachment>,
}

impl VideoRequest {
    /// Which of the three routes this request is on. Recorded on the artifact so
    /// "why did this clip come out of a clip" is answerable afterwards.
    pub fn mode(&self) -> &'static str {
        match &self.reference {
            Some(reference) if reference.is_video() => "video_to_video",
            Some(reference) if reference.is_image() => "image_to_video",
            _ => "text_to_video",
        }
    }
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

/// video → text (`MEDIA.md` §6). `duration_ms` is what the understanding call is
/// billed on, so it travels with the text rather than being looked up again.
#[derive(Debug, Clone)]
pub struct VideoUnderstanding {
    pub text: String,
    pub duration_ms: i64,
    pub provider: String,
    pub model: String,
    /// `second` for every real provider (`MEDIA.md` §8); carried so the workflow meters
    /// with the binding's unit instead of a constant of its own.
    pub unit: String,
    pub cost_micros: i64,
}

impl VideoUnderstanding {
    /// Seconds of video the call is billed for — the unit MEDIA.md §8 assigns to
    /// understanding, rounded up because a provider does not discount a partial second.
    pub fn seconds(&self) -> f64 {
        (self.duration_ms.max(0) as f64 / 1000.0).max(1.0).ceil()
    }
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
    /// The unit this result is billed in (`MEDIA.md` §8) — it comes from the binding, so a
    /// workflow meters with the provider's unit rather than assuming one.
    pub unit: String,
    pub cost_micros: i64,
    pub prompt: String,
}

/// What one call wants to put into a binding (`MODEL_BINDINGS.md` §3): a fixed context,
/// never a free-form map. Attachments arrive with a minted, signed url — the executor
/// never sees a user token and never sees bytes.
#[derive(Debug, Clone, Default)]
pub struct Invocation {
    /// The caller's text: a question for understanding, a prompt for generation.
    pub prompt: Option<String>,
    /// The first attachment of each modality. A single-input binding reads these, and so
    /// does the cost estimate, so a call with one image and a call with five images bill the
    /// same way. `attachments` carries the full ordered list.
    pub video: Option<Attachment>,
    pub image: Option<Attachment>,
    pub audio: Option<Attachment>,
    /// Every attachment the call supplies, in the caller's order. An array-shaped binding
    /// field receives all of them (`{"image_urls": [u1, u2]}`); a scalar field receives only
    /// the first, which is what the contract says it does.
    pub attachments: Vec<Attachment>,
    /// Requested output length for a generation call (seconds).
    pub duration_sec: Option<u32>,
    pub aspect: Option<String>,
    /// `detailed_analysis` — the understanding binding's own toggle.
    pub detailed: Option<bool>,
    /// A synthesis voice. Not part of the fixed field vocabulary (§2), so it rides beside
    /// `fields.extras` the way Fal's own payloads do.
    pub voice: Option<String>,
}

impl Invocation {
    /// The media this call supplies, in order: the multi-attachment list when the caller set
    /// one, otherwise the single slots appended in modality order.
    pub fn media(&self) -> Vec<&Attachment> {
        if self.attachments.is_empty() {
            [
                self.video.as_ref(),
                self.image.as_ref(),
                self.audio.as_ref(),
            ]
            .into_iter()
            .flatten()
            .collect()
        } else {
            self.attachments.iter().collect()
        }
    }

    /// Every value of one modality, in the caller's order — what an array field is built
    /// from. Empty values are dropped so a binding never posts `[null]`.
    pub fn urls(&self, modality: &str) -> Vec<String> {
        self.media()
            .into_iter()
            .filter(|attachment| attachment.modality == modality)
            .filter_map(|attachment| attachment.url.clone())
            .filter(|url| !url.trim().is_empty())
            .collect()
    }
}

/// One answer from one binding: text for understanding/transcription, bytes for
/// generation and synthesis, and the quantity the money came from.
#[derive(Debug, Clone)]
pub struct ModelOutcome {
    pub text: Option<String>,
    pub bytes: Option<Vec<u8>>,
    pub content_type: Option<String>,
    /// What the call is *about*: `video` for understanding, `audio` for stt/tts.
    pub modality: String,
    pub provider: String,
    pub model: String,
    /// The binding's unit, carried so the workflow meters instead of assuming.
    pub unit: String,
    /// How many units were billed — seconds, minutes, kchar or images.
    pub quantity: f64,
    pub cost_micros: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<i64>,
}

/// What one call is billed for, in the unit the binding names (`MODEL_BINDINGS.md` §2).
/// Rounded up where the vendor does: a provider does not discount a partial second, and a
/// ceil here is the same arithmetic `MEDIA.md` §8 documents for understanding.
pub fn billed_quantity(unit: &str, invocation: &Invocation) -> f64 {
    let media_ms = invocation
        .video
        .as_ref()
        .or(invocation.audio.as_ref())
        .and_then(|a| a.duration_ms)
        .unwrap_or(0)
        .max(0);
    match unit {
        "second" => invocation
            .duration_sec
            .map(|secs| f64::from(secs.max(1)))
            .unwrap_or_else(|| (media_ms as f64 / 1000.0).max(1.0).ceil()),
        "minute" => media_ms as f64 / 60_000.0,
        "kchar" => invocation
            .prompt
            .as_deref()
            .map(|prompt| prompt.chars().count() as f64 / 1000.0)
            .unwrap_or(0.0),
        // One job, one price: a model that bills per generation has no length to multiply
        // by, so the quantity is exactly 1 and the price is the whole cost.
        "job" => 1.0,
        // `image`, and anything else a provider sells per request.
        _ => 1.0,
    }
}

/// What a call is billed once the output exists. A per-megapixel binding bills for the
/// size it produced, which is only known after the artifact is in hand; everything else
/// bills the quantity computed from the request. One rule, both providers, so a mock run
/// and a live run cannot disagree about what a call cost.
pub fn billed_after_output(
    unit: &str,
    price_micros: i64,
    quantity: f64,
    width: Option<u32>,
    height: Option<u32>,
) -> (f64, i64) {
    if unit == "megapixel" {
        if let (Some(w), Some(h)) = (width, height) {
            if w > 0 && h > 0 {
                let megapixels = f64::from(w) * f64::from(h) / 1_000_000.0;
                return (megapixels, cost_micros(price_micros, megapixels));
            }
        }
    }
    (quantity, cost_micros(price_micros, quantity))
}

/// Integer money: one rounding, at the end, and never a float on the wire. The pre-submit
/// estimate and the invoice both go through here, so a budget refusal and a usage record
/// cannot disagree about what a call costs.
pub fn cost_micros(price_micros: i64, quantity: f64) -> i64 {
    (price_micros as f64 * quantity).round() as i64
}

/// What a call would cost if it ran now, from the binding's price and the request's declared
/// inputs. This is the number a budget ceiling is checked against **before** the vendor is
/// called — a generated clip cannot be un-bought.
pub fn estimate_cost_micros(binding: &ModelBinding, invocation: &Invocation) -> i64 {
    cost_micros(
        binding.price_micros,
        billed_quantity(&binding.unit, invocation),
    )
}

pub type ProgressSink = Arc<dyn Fn(u8, &str) + Send + Sync>;

/// For calls that have no progress to report (transcription, speech).
fn silent_sink() -> ProgressSink {
    Arc::new(|_: u8, _: &str| {})
}

#[async_trait]
pub trait Media: Send + Sync {
    fn provider_name(&self) -> &'static str;

    /// A handle bound to this app's own provider key for one step (BYOK). The mock
    /// ignores it; Fal prefers it over any deployment-level key.
    fn with_key(
        &self,
        key: Option<crate::providers::llm::SecretString>,
    ) -> std::sync::Arc<dyn Media>;
    fn capabilities(&self) -> MediaCapabilities;
    /// The declarative bindings this provider would use, so a `GET /v1/models` can list
    /// "which model, which capability, which price" without knowing any provider's shape.
    /// Empty for a provider that has no table (it reads config directly).
    fn model_bindings(&self) -> Vec<ModelBinding> {
        Vec::new()
    }
    /// One call, against one binding — the single executor every model path shares
    /// (`MODEL_BINDINGS.md` §1, §4). `chat`, `studio_job` and `model_call` all end here, so
    /// a new model stays a config row rather than a second code path.
    async fn invoke(
        &self,
        binding: &ModelBinding,
        request: Invocation,
        progress: ProgressSink,
    ) -> anyhow::Result<ModelOutcome>;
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
    /// video → text, one journaled call (`MEDIA.md` §6). `prompt` is the user's
    /// question or a caption instruction, never a rewrite of the video.
    async fn understand_video(
        &self,
        attachment: &Attachment,
        prompt: &str,
        detailed: bool,
    ) -> anyhow::Result<VideoUnderstanding>;
    async fn speak(&self, req: SpeechRequest) -> anyhow::Result<MediaResult>;
}

// ───────────────────────────────── fal ─────────────────────────────────────

pub struct Fal {
    client: reqwest::Client,
    cfg: Config,
    /// Per-request app key (BYOK). `None` falls back to the deployment key.
    key_override: Option<crate::providers::llm::SecretString>,
    /// One declarative descriptor per capability. `understand_video` and `generate_video`
    /// are dispatched entirely from these, so a new model id — or a vendor with different
    /// field names — is configuration, not code (`providers::binding`).
    bindings: Vec<ModelBinding>,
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

/// `images.0.url` sits beside `images.0.width` in Fal's payloads, so the artifact records
/// a size the provider reported rather than one this runtime invented (there is no image
/// decoder here on purpose — MEDIA.md §11).
fn sibling_dimension(response: &Value, path: &str, field: &str) -> Option<u32> {
    let base = path.strip_suffix(".url")?;
    crate::providers::binding::get_path(response, &format!("{base}.{field}"))?
        .as_u64()
        .map(|value| value as u32)
}

impl Fal {
    pub fn new(cfg: Config) -> Self {
        let bindings = ModelBinding::load(
            ModelBinding::fal_defaults(&cfg),
            cfg.media.bindings.as_ref(),
        );
        Self::with_bindings(cfg, bindings)
    }

    /// The constructor an app-level override uses: same executor, a different table.
    pub fn with_bindings(cfg: Config, bindings: Vec<ModelBinding>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .expect("http client");
        Self {
            client,
            cfg,
            key_override: None,
            bindings,
        }
    }

    /// The bindings this provider would use — what a `GET /v1/models` reports, and what
    /// makes "which model ran, at what price" answerable without reading code.
    pub fn bindings(&self) -> &[ModelBinding] {
        &self.bindings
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
        if self.key_override.is_none() && self.cfg.media.api_key.trim().is_empty() {
            return Err(MediaError::Provider("fal: FAL_KEY is not set".into()).into());
        }
        Ok(model.to_string())
    }

    /// The binding for a capability, or `media_unsupported`. A binding without a model id
    /// is not in the table at all, so this is the same fail-closed gate as `model()`.
    fn binding(&self, capability: &str) -> anyhow::Result<&ModelBinding> {
        self.bindings
            .iter()
            .find(|binding| binding.capability == capability)
            .ok_or_else(|| {
                MediaError::Unsupported(format!(
                    "{capability} is not configured for provider 'fal'; set the model id in \
                     config (media.<capability>_model) or add a binding"
                ))
                .into()
            })
    }

    /// `Key <key>` for Fal, the named env var's value, from the binding rather than from a
    /// hardcoded assumption about the vendor.
    fn credential(&self, binding: &ModelBinding) -> String {
        if let Some(key) = &self.key_override {
            return key.0.clone();
        }
        binding
            .auth_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.cfg.media.api_key.clone())
    }

    /// `binding.unavailable` with the app's own key taken into account: a missing
    /// credential is satisfied by `key_override`, every other reason still applies.
    fn unavailable_for(&self, binding: &ModelBinding) -> Option<String> {
        match binding.unavailable(&self.cfg) {
            Some(reason) if reason.starts_with("credential") => {
                if self.key_override.is_some() {
                    None
                } else {
                    Some(reason)
                }
            }
            other => other,
        }
    }

    fn authorised(
        &self,
        request: reqwest::RequestBuilder,
        binding: &ModelBinding,
    ) -> reqwest::RequestBuilder {
        if binding.auth_header.trim().is_empty() {
            return request;
        }
        let key = self.credential(binding);
        let value = if binding.auth_scheme.trim().is_empty() {
            key
        } else {
            format!("{} {key}", binding.auth_scheme.trim())
        };
        request.header(binding.auth_header.trim(), value)
    }

    /// Poll a queued job until it answers, until it fails, or until `media.poll_max_wait_ms`
    /// has elapsed.
    ///
    /// The deadline is configuration, not a constant: the previous shape — 180 iterations of
    /// a fixed 1 s sleep — was a ~180 s ceiling nobody could raise, and a measured 280 s
    /// Kling Pro job tripped it. The interval starts at 250 ms and doubles to 1 s, so a 4 s
    /// image job is still answered promptly while a 6-minute clip costs a few hundred GETs
    /// rather than thousands.
    async fn poll(
        &self,
        binding: &ModelBinding,
        status_url: &str,
        response_url: &str,
        progress: &ProgressSink,
    ) -> anyhow::Result<Value> {
        let deadline_ms = self.cfg.media.poll_max_wait_ms.max(0) as u64;
        let started = std::time::Instant::now();
        let mut interval = Duration::from_millis(POLL_FIRST_INTERVAL_MS);
        loop {
            tokio::time::sleep(interval).await;
            let resp: Value = self
                .authorised(self.client.get(status_url), binding)
                .send()
                .await?
                .json()
                .await
                .unwrap_or_else(|_| json!({}));
            let status = resp.get("status").and_then(|s| s.as_str()).unwrap_or("");
            let elapsed_ms = started.elapsed().as_millis() as u64;
            // 95 % is the ceiling a poll can honestly report: the last 5 % is the download
            // of the generated bytes, which happens after this loop.
            // checked_div, not a manual zero check: clippy 1.100 rejects the
            // hand-rolled form (manual_checked_ops) and the intent is the same.
            let percent = elapsed_ms
                .saturating_mul(95)
                .checked_div(deadline_ms)
                .unwrap_or(95)
                .min(95) as u8;
            progress(percent, &format!("provider:{status}"));
            match status {
                "COMPLETED" => {
                    let out: Value = self
                        .authorised(self.client.get(response_url), binding)
                        .send()
                        .await?
                        .json()
                        .await?;
                    return Ok(out);
                }
                "FAILED" | "ERROR" => {
                    return Err(MediaError::Provider(format!("fal request failed: {resp}")).into())
                }
                _ => {}
            }
            // Checked after the status read, so a job that completes exactly at the deadline
            // is a success rather than a failure with a finished answer in hand.
            if elapsed_ms >= deadline_ms {
                return Err(MediaError::Provider(format!(
                    "provider: {} did not finish within {deadline_ms} ms (media.poll_max_wait_ms)",
                    binding.model
                ))
                .into());
            }
            interval = (interval * 2).min(Duration::from_millis(POLL_MAX_INTERVAL_MS));
        }
    }

    /// One HTTP exchange, driven entirely by the binding: endpoint, credential header and
    /// transport. A `queue` binding polls `status_url`; a `sync` binding takes the POST
    /// body as the answer. A queue response without a `status_url` is returned as-is,
    /// because Fal answers synchronously for some models even on a queue URL.
    async fn execute(
        &self,
        binding: &ModelBinding,
        body: Value,
        progress: &ProgressSink,
    ) -> anyhow::Result<Value> {
        let url = binding.endpoint(&self.cfg.media.base_url);
        let resp = self
            .authorised(self.client.post(&url).json(&body), binding)
            .send()
            .await?;
        let resp: Value = resp.error_for_status()?.json().await?;
        if !binding.is_queued() || resp.get("status_url").is_none() {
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
        self.poll(binding, &status_url, &response_url, progress)
            .await
    }

    /// Submit one job for a bare model id. The operations that are still model-id driven
    /// (image, transcription, speech) keep this entry point; the two that are
    /// requirement-critical go through `execute` with a binding.
    async fn run(
        &self,
        model: &str,
        body: Value,
        progress: &ProgressSink,
    ) -> anyhow::Result<Value> {
        let legacy = ModelBinding {
            capability: "adhoc".into(),
            provider: "fal".into(),
            model: model.to_string(),
            endpoint: None,
            transport: crate::providers::binding::TRANSPORT_QUEUE.into(),
            auth: None,
            auth_header: "Authorization".into(),
            auth_env: Some("FAL_KEY".into()),
            auth_scheme: "Key".into(),
            fields: crate::providers::binding::FieldMap::default(),
            result_paths: Vec::new(),
            unit: "request".into(),
            price_micros: 0,
        };
        self.execute(&legacy, body, progress).await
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

    fn with_key(
        &self,
        key: Option<crate::providers::llm::SecretString>,
    ) -> std::sync::Arc<dyn Media> {
        std::sync::Arc::new(Fal {
            client: self.client.clone(),
            cfg: self.cfg.clone(),
            key_override: key,
            bindings: self.bindings.clone(),
        })
    }

    fn capabilities(&self) -> MediaCapabilities {
        // The table *is* the capability statement: a binding with a model id exists, or the
        // deployment cannot do that modality. Image/audio still read their ids from config
        // because their call sites are model-id driven.
        MediaCapabilities {
            image: !self.cfg.media.model.trim().is_empty(),
            video: self.bindings.iter().any(|b| b.capability == "video"),
            video_understanding: self
                .bindings
                .iter()
                .any(|b| b.capability == "video_understanding"),
            transcribe: !self.cfg.media.stt_model.trim().is_empty(),
            speech: !self.cfg.media.tts_model.trim().is_empty(),
        }
    }

    fn model_bindings(&self) -> Vec<ModelBinding> {
        self.bindings.clone()
    }

    /// The one executor (`MODEL_BINDINGS.md` §1). The binding names the endpoint, the
    /// header, the fields and the result path; this function only does the HTTP the
    /// transport asks for, reads the answer out of the declared path, and bills in the
    /// declared unit.
    async fn invoke(
        &self,
        binding: &ModelBinding,
        request: Invocation,
        progress: ProgressSink,
    ) -> anyhow::Result<ModelOutcome> {
        if binding.model.trim().is_empty() {
            return Err(MediaError::Unsupported(format!(
                "{} is not configured for provider 'fal'",
                binding.capability
            ))
            .into());
        }
        // Unavailable now (no key, unimplemented transport) is the same failure
        // `GET /v1/models` reports — raised before any HTTP call, never a 500.
        if let Some(reason) = self.unavailable_for(binding) {
            return Err(MediaError::Unsupported(reason).into());
        }
        // §3: a capability that receives a modality it cannot pass to the model is
        // `media_invalid` **before** any HTTP call — and so is a media input with no
        // reachable url, because Fal takes urls and never bytes.
        for attachment in request.media() {
            let field = match attachment.modality.as_str() {
                "video" => binding.fields.video_url.as_ref(),
                "audio" => binding.fields.audio_url.as_ref(),
                _ => binding.fields.image_url.as_ref(),
            };
            if field.is_none() {
                return Err(MediaError::Invalid(format!(
                    "binding '{}' has no field for the {} input",
                    binding.model, attachment.modality
                ))
                .into());
            }
            Self::reference_url(attachment, &binding.capability)?;
        }
        // One semantic input, every attachment of that modality: an array-shaped field gets
        // the whole ordered list, a scalar field gets the first (§2.6).
        let video_urls = request.urls("video");
        let image_urls = request.urls("image");
        let audio_urls = request.urls("audio");
        let mut body = binding.request_body(&BindingInputs {
            prompt: request.prompt.as_deref(),
            video_url: request.video.as_ref().and_then(|a| a.url.as_deref()),
            image_url: request.image.as_ref().and_then(|a| a.url.as_deref()),
            audio_url: request.audio.as_ref().and_then(|a| a.url.as_deref()),
            video_urls: &video_urls,
            image_urls: &image_urls,
            audio_urls: &audio_urls,
            duration_sec: request.duration_sec,
            aspect: request.aspect.as_deref(),
            detailed: request.detailed,
        });
        // `voice` is not in the fixed field vocabulary (§2), so a caller-supplied voice
        // rides beside `fields.extras` — the same place Fal's own payloads put it.
        if let Some(voice) = request.voice.as_deref() {
            if let Some(body) = body.as_object_mut() {
                body.insert("voice".into(), json!(voice));
            }
        }
        progress(5, "queued");
        let response = self.execute(binding, body, &progress).await?;
        let (path, answer) = binding.result_with_path(&response).ok_or_else(|| {
            MediaError::Provider(format!(
                "{}: no answer at {:?} in {response}",
                binding.model, binding.result_paths
            ))
        })?;
        let quantity = billed_quantity(&binding.unit, &request);
        // Integer money: one rounding, at the end, and never a float on the wire.
        let cost_micros = cost_micros(binding.price_micros, quantity);
        let provider = binding.provider_or("fal").to_string();
        let model = binding.model.clone();
        let unit = binding.unit.clone();
        let media_duration_ms = request
            .video
            .as_ref()
            .or(request.audio.as_ref())
            .and_then(|a| a.duration_ms);

        // Text out: understanding and transcription. Everything else answers with a url
        // the vendor hosts, which the runtime downloads and stores as an artifact.
        let text_answer = matches!(binding.capability.as_str(), "video_understanding" | "stt");
        if text_answer {
            progress(100, "done");
            return Ok(ModelOutcome {
                text: Some(answer),
                bytes: None,
                content_type: None,
                modality: if binding.capability == "stt" {
                    "audio".into()
                } else {
                    "video".into()
                },
                provider,
                model,
                unit,
                quantity,
                cost_micros,
                width: None,
                height: None,
                duration_ms: media_duration_ms,
            });
        }
        let bytes = self.download(&answer).await?;
        let content_type = content_type_from_url(&answer);
        let duration_ms = match binding.capability.as_str() {
            "video" => request
                .duration_sec
                .map(|secs| i64::from(secs.max(1)) * 1000)
                .or(media_duration_ms),
            "tts" if content_type == "audio/wav" => crate::providers::wav::duration_ms(&bytes),
            _ => None,
        };
        // Prefer what the response says; fall back to the artifact's own header, because a
        // per-megapixel price needs the produced size and not every vendor repeats it.
        let decoded = crate::providers::png::dimensions(&bytes);
        let width = sibling_dimension(&response, &path, "width").or(decoded.map(|(w, _)| w));
        let height = sibling_dimension(&response, &path, "height").or(decoded.map(|(_, h)| h));
        // A per-megapixel model bills for what it produced; the size is only known now, so
        // the quantity and the money move together, from one raw product.
        let (billed_quantity, billed_cost_micros) =
            billed_after_output(&binding.unit, binding.price_micros, quantity, width, height);
        progress(100, "done");
        Ok(ModelOutcome {
            text: None,
            bytes: Some(bytes),
            content_type: Some(content_type),
            modality: match binding.capability.as_str() {
                "image" => "image",
                "tts" => "audio",
                _ => "video",
            }
            .into(),
            provider,
            model,
            unit,
            quantity: billed_quantity,
            cost_micros: billed_cost_micros,
            width,
            height,
            duration_ms,
        })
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
                unit: "image".into(),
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
        let binding = self.binding("video")?;
        progress(5, "queued");
        // The reference URL outlives the input struct, so it is resolved first: a clip goes
        // to `video_url` (video-to-video), a still to `image_url` (image-to-video).
        let reference_url = match &req.reference {
            Some(reference) => {
                if !reference.is_image() && !reference.is_video() {
                    return Err(MediaError::Invalid(format!(
                        "video generation needs an image or a video reference, got {}",
                        reference.modality
                    ))
                    .into());
                }
                Some(Self::reference_url(reference, "video generation")?)
            }
            None => None,
        };
        let is_video_reference = req.reference.as_ref().is_some_and(|r| r.is_video());
        let body = binding.request_body(&BindingInputs {
            prompt: Some(&req.prompt),
            video_url: if is_video_reference {
                reference_url.as_deref()
            } else {
                None
            },
            image_url: if reference_url.is_some() && !is_video_reference {
                reference_url.as_deref()
            } else {
                None
            },
            duration_sec: Some(req.duration_sec),
            aspect: Some(&req.aspect),
            ..Default::default()
        });
        let result = self.execute(binding, body, &progress).await?;
        let url = binding
            .result(&result)
            .ok_or_else(|| MediaError::Provider(format!("fal: no video url in {result}")))?;
        let bytes = self.download(&url).await?;
        progress(100, "done");
        Ok(MediaResult {
            bytes,
            content_type: content_type_from_url(&url),
            modality: "video".into(),
            width: None,
            height: None,
            duration_ms: Some(i64::from(req.duration_sec) * 1000),
            provider: "fal".into(),
            model: binding.model.clone(),
            unit: binding.unit.clone(),
            cost_micros: binding.price_micros * i64::from(req.duration_sec.max(1)),
            prompt: req.prompt,
        })
    }

    async fn transcribe(&self, attachment: &Attachment) -> anyhow::Result<Transcription> {
        let binding = self.binding("stt")?;
        if self.credential(binding).trim().is_empty() {
            return Err(MediaError::Provider("fal: FAL_KEY is not set".into()).into());
        }
        let audio_url = Self::reference_url(attachment, "transcription")?;
        // Binding-driven (MODEL_BINDINGS.md): model, field names and literal extras
        // (task=transcribe) live on the binding; MEDIA_BINDINGS can swap vendors.
        let body = binding.request_body(&BindingInputs {
            audio_url: Some(&audio_url),
            ..Default::default()
        });
        let result = self.execute(binding, body, &silent_sink()).await?;
        let text = binding
            .result(&result)
            .or_else(|| {
                result
                    .get("text")
                    .or_else(|| result.get("transcription"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .ok_or_else(|| MediaError::Provider(format!("fal: no transcript in {result}")))?;
        let duration_ms = attachment.duration_ms.unwrap_or(0).max(0);
        Ok(Transcription {
            text,
            duration_ms,
            provider: binding.provider_or("fal").to_string(),
            model: binding.model.clone(),
            cost_micros: (self.cfg.media.price_micros_per_minute * duration_ms) / 60_000,
        })
    }

    /// `fal-ai/video-understanding` (`{output}`) and `fal-ai/marlin` (`{text}`) are the
    /// same call to the same executor: the payload and the result path are the binding's
    /// business (`providers::binding`). This is why `chat` needs no media code of its own.
    async fn understand_video(
        &self,
        attachment: &Attachment,
        prompt: &str,
        detailed: bool,
    ) -> anyhow::Result<VideoUnderstanding> {
        let binding = self.binding("video_understanding")?.clone();
        let duration_ms = attachment.duration_ms.unwrap_or(0).max(0);
        let outcome = self
            .invoke(
                &binding,
                Invocation {
                    prompt: Some(prompt.to_string()),
                    video: Some(attachment.clone()),
                    detailed: Some(detailed),
                    ..Default::default()
                },
                silent_sink(),
            )
            .await?;
        Ok(VideoUnderstanding {
            text: outcome.text.unwrap_or_default(),
            duration_ms,
            provider: outcome.provider,
            model: outcome.model,
            unit: outcome.unit,
            cost_micros: outcome.cost_micros,
        })
    }

    async fn speak(&self, req: SpeechRequest) -> anyhow::Result<MediaResult> {
        let binding = self.binding("tts")?;
        if self.credential(binding).trim().is_empty() {
            return Err(MediaError::Provider("fal: FAL_KEY is not set".into()).into());
        }
        let chars = req.text.chars().count() as i64;
        let mut body = binding.request_body(&BindingInputs {
            prompt: Some(&req.text),
            ..Default::default()
        });
        // `voice` is not in the fixed field vocabulary; a caller-supplied voice rides
        // beside `fields.extras` (models that declare a `voice` field accept it).
        if let Some(voice) = &req.voice {
            body["voice"] = json!(voice);
        }
        let result = self.execute(binding, body, &silent_sink()).await?;
        let url = binding
            .result(&result)
            .or_else(|| {
                result
                    .pointer("/audio/url")
                    .or_else(|| result.get("audio_url"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .ok_or_else(|| MediaError::Provider(format!("fal: no audio url in {result}")))?;
        let bytes = self.download(&url).await?;
        let content_type = content_type_from_url(&url);
        Ok(MediaResult {
            duration_ms: crate::providers::wav::duration_ms(&bytes),
            bytes,
            content_type,
            modality: "audio".into(),
            width: None,
            height: None,
            provider: binding.provider_or("fal").to_string(),
            model: binding.model.clone(),
            unit: binding.unit.clone(),
            cost_micros: (binding.price_micros * chars) / 1000,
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

    fn with_key(
        &self,
        _key: Option<crate::providers::llm::SecretString>,
    ) -> std::sync::Arc<dyn Media> {
        std::sync::Arc::new(MockMedia {
            cfg: self.cfg.clone(),
        })
    }

    /// Everything in dev, nothing in production: a production deployment that was left on
    /// MEDIA_PROVIDER=mock must not advertise fake media as available or run mock jobs for
    /// paying customers. Capability gating is still exercised in dev/tests.
    fn capabilities(&self) -> MediaCapabilities {
        if self.cfg.env_name == "production" {
            MediaCapabilities::none()
        } else {
            MediaCapabilities::all()
        }
    }

    /// The mock's own table in dev: five capabilities, `sync` transport, no credential.
    /// Empty in production for the same reason `capabilities()` is none there.
    fn model_bindings(&self) -> Vec<ModelBinding> {
        if self.cfg.env_name == "production" {
            Vec::new()
        } else {
            ModelBinding::mock_defaults(&self.cfg)
        }
    }

    /// The mock executes every capability the daemon does, so `model_call` is exercised
    /// offline end to end — with real bytes (PNG, WAV, GIF) and deterministic text, which
    /// is what lets the suite assert formats and costs instead of trusting them.
    async fn invoke(
        &self,
        binding: &ModelBinding,
        request: Invocation,
        progress: ProgressSink,
    ) -> anyhow::Result<ModelOutcome> {
        let estimated = billed_quantity(&binding.unit, &request);
        // Text answers have no output size; the request's own quantity is the bill.
        let (quantity, cost_micros) =
            billed_after_output(&binding.unit, binding.price_micros, estimated, None, None);
        let prompt = request.prompt.clone().unwrap_or_default();
        let finish = |result: MediaResult| {
            let (quantity, cost_micros) = billed_after_output(
                &binding.unit,
                binding.price_micros,
                estimated,
                result.width,
                result.height,
            );
            ModelOutcome {
                text: None,
                bytes: Some(result.bytes),
                content_type: Some(result.content_type),
                modality: result.modality,
                provider: "mock".into(),
                model: binding.model.clone(),
                unit: binding.unit.clone(),
                quantity,
                cost_micros,
                width: result.width,
                height: result.height,
                duration_ms: result.duration_ms,
            }
        };
        match binding.capability.as_str() {
            "image" => {
                let seed = crate::prompt::estimate_tokens(&prompt) as u64;
                let images = self
                    .generate_image(
                        ImageRequest {
                            prompt,
                            negative_prompt: None,
                            count: 1,
                            width: 768,
                            height: 960,
                            seed,
                            variant: (seed % 4) as u8,
                            // A still input makes this img2img, exactly like studio_job.
                            reference: request.image.clone(),
                        },
                        progress,
                    )
                    .await?;
                let first = images
                    .into_iter()
                    .next()
                    .ok_or_else(|| MediaError::Provider("mock produced no image".into()))?;
                Ok(finish(first))
            }
            "video" => {
                let video = self
                    .generate_video(
                        VideoRequest {
                            prompt,
                            duration_sec: request.duration_sec.unwrap_or(4),
                            aspect: request.aspect.clone().unwrap_or_else(|| "16:9".to_string()),
                            // A clip reference is video-to-video, a still is image-to-video.
                            reference: request.video.clone().or(request.image.clone()),
                        },
                        progress,
                    )
                    .await?;
                Ok(finish(video))
            }
            "video_understanding" => {
                let attachment = request.video.clone().ok_or_else(|| {
                    MediaError::Invalid("video understanding needs a video attachment".into())
                })?;
                let understanding = self
                    .understand_video(
                        &attachment,
                        request.prompt.as_deref().unwrap_or_default(),
                        request.detailed.unwrap_or(false),
                    )
                    .await?;
                Ok(ModelOutcome {
                    text: Some(understanding.text),
                    bytes: None,
                    content_type: None,
                    modality: "video".into(),
                    provider: "mock".into(),
                    model: binding.model.clone(),
                    unit: binding.unit.clone(),
                    quantity,
                    cost_micros,
                    width: None,
                    height: None,
                    duration_ms: Some(understanding.duration_ms),
                })
            }
            "stt" => {
                let attachment = request
                    .audio
                    .clone()
                    .ok_or_else(|| MediaError::Invalid("stt needs an audio attachment".into()))?;
                let transcription = self.transcribe(&attachment).await?;
                Ok(ModelOutcome {
                    text: Some(transcription.text),
                    bytes: None,
                    content_type: None,
                    modality: "audio".into(),
                    provider: "mock".into(),
                    model: binding.model.clone(),
                    unit: binding.unit.clone(),
                    quantity,
                    cost_micros,
                    width: None,
                    height: None,
                    duration_ms: Some(transcription.duration_ms),
                })
            }
            "tts" => {
                if prompt.trim().is_empty() {
                    return Err(MediaError::Invalid("tts needs input text".into()).into());
                }
                let audio = self
                    .speak(SpeechRequest {
                        text: prompt,
                        voice: request.voice.clone(),
                    })
                    .await?;
                Ok(finish(audio))
            }
            other => Err(MediaError::Unsupported(format!(
                "capability '{other}' is not implemented by the mock provider"
            ))
            .into()),
        }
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
                unit: "image".into(),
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
            unit: "second".into(),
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

    /// Deterministic from the attachment (name, mime, duration), never from the clock or
    /// the network, so a replayed run and a fresh run agree and the suite can assert that
    /// the description reached the model and the output.
    async fn understand_video(
        &self,
        attachment: &Attachment,
        prompt: &str,
        detailed: bool,
    ) -> anyhow::Result<VideoUnderstanding> {
        if !attachment.is_video() {
            return Err(MediaError::Invalid(format!(
                "video understanding needs a video attachment, got {}",
                attachment.modality
            ))
            .into());
        }
        let duration_ms = attachment.duration_ms.unwrap_or(0).max(0);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let name = attachment
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or("clip");
        let seconds = duration_ms as f64 / 1000.0;
        let mut text = format!(
            "Mock description: {name} ({}) runs {seconds:.1} s. A hand-held camera pans \
             across a quiet outdoor scene and a person walks out of frame near the end.",
            attachment.mime
        );
        if detailed {
            text.push_str(
                " The light is low, there is no on-screen text, and no audio is audible.",
            );
        }
        // The prompt is what a real provider is asked; the mock records that it was asked
        // nothing more, so a test can tell "the question was sent" from "it was ignored".
        if !prompt.trim().is_empty() {
            text.push_str(&format!(
                " [asked: {}]",
                prompt
                    .split_whitespace()
                    .take(6)
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
        let billed_seconds = (seconds.max(1.0)).ceil() as i64;
        Ok(VideoUnderstanding {
            text,
            duration_ms,
            provider: "mock".into(),
            model: "mock-video-understanding-v1".into(),
            unit: "second".into(),
            cost_micros: self.cfg.media.price_micros_per_second_understanding * billed_seconds,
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
            unit: "kchar".into(),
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

    fn video_attachment(duration_ms: i64) -> Attachment {
        let mut attachment = Attachment::new(Uuid::new_v4(), "video", "video/mp4");
        attachment.name = Some("clip.mp4".into());
        attachment.bytes = Some(2048);
        attachment.duration_ms = Some(duration_ms);
        attachment
    }

    #[tokio::test]
    async fn the_mock_describes_a_clip_deterministically_and_names_it() {
        let attachment = video_attachment(1500);
        let first = mock()
            .understand_video(&attachment, "what happens at the end?", false)
            .await
            .unwrap();
        let second = mock()
            .understand_video(&attachment, "what happens at the end?", false)
            .await
            .unwrap();
        assert_eq!(first.text, second.text);
        assert!(first
            .text
            .starts_with("Mock description: clip.mp4 (video/mp4)"));
        assert!(first.text.contains("1.5 s"));
        assert!(first.text.contains("what happens at")); // the question reached the provider
        assert_eq!(first.duration_ms, 1500);
        // 1.5 s rounds up to 2 s at 2,000 µ$/s — the unit MEDIA.md §8 assigns
        assert_eq!(first.seconds(), 2.0);
        assert_eq!(first.cost_micros, 4_000);
    }

    #[tokio::test]
    async fn understanding_a_non_video_attachment_is_media_invalid() {
        let mut attachment = Attachment::new(Uuid::new_v4(), "audio", "audio/wav");
        attachment.data = Some(wav::encode_pcm16_mono(&[0i16; 8], 8000));
        let err = mock()
            .understand_video(&attachment, "x", false)
            .await
            .unwrap_err();
        assert_eq!(to_app_error(err).code(), "media_invalid");
    }

    /// The live path is the one that needs a URL: Fal takes `video_url`, not bytes. The
    /// mock derives everything from metadata, so it works offline — which is exactly why
    /// this is asserted on the adapter, not through the workflow.
    #[tokio::test]
    async fn fal_understanding_needs_a_fetchable_url_before_any_spend() {
        let mut cfg = crate::config::test_config();
        cfg.media.provider = "fal".into();
        cfg.media.api_key = "key".into();
        let fal = Fal::new(cfg);
        assert!(fal.capabilities().video_understanding);
        let attachment = video_attachment(2000); // no url, no data
        let err = fal
            .understand_video(&attachment, "x", false)
            .await
            .unwrap_err();
        assert_eq!(to_app_error(err).code(), "media_invalid");

        // …and with no model id the capability itself is false: fail closed, not a call.
        let mut cfg = crate::config::test_config();
        cfg.media.provider = "fal".into();
        cfg.media.api_key = "key".into();
        cfg.media.video_understanding_model = String::new();
        let fal = Fal::new(cfg);
        assert!(!fal.capabilities().video_understanding);
        let err = fal
            .understand_video(&attachment, "x", false)
            .await
            .unwrap_err();
        assert_eq!(to_app_error(err).code(), "media_unsupported");
    }

    #[test]
    fn a_video_reference_makes_the_request_video_to_video() {
        let mut request = VideoRequest {
            prompt: "x".into(),
            duration_sec: 4,
            aspect: "16:9".into(),
            reference: None,
        };
        assert_eq!(request.mode(), "text_to_video");
        request.reference = Some(video_attachment(2000));
        assert_eq!(request.mode(), "video_to_video");
        let mut still = Attachment::new(Uuid::new_v4(), "image", "image/png");
        still.data = Some(png::render_abstract(1, 0, 8, 8));
        request.reference = Some(still);
        assert_eq!(request.mode(), "image_to_video");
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

    // ── the queue poll deadline ────────────────────────────────────────────

    /// A status endpoint that answers each request with the next scripted body and closes
    /// the connection — enough to drive `poll` against a real HTTP client without a vendor.
    fn spawn_status_server(bodies: Vec<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
        tokio::spawn(async move {
            for body in bodies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        format!("http://{addr}")
    }

    fn queued_binding() -> ModelBinding {
        ModelBinding {
            capability: "video".into(),
            provider: "fal".into(),
            model: "fal-ai/kling-video/v1.6/pro/text-to-video".into(),
            endpoint: None,
            transport: crate::providers::binding::TRANSPORT_QUEUE.into(),
            auth: None,
            auth_header: "Authorization".into(),
            auth_env: None,
            auth_scheme: "Key".into(),
            fields: crate::providers::binding::FieldMap::default(),
            result_paths: vec!["video.url".into()],
            unit: "second".into(),
            price_micros: 40_000,
        }
    }

    fn fal_waiting(poll_max_wait_ms: i64) -> Fal {
        let mut cfg = crate::config::test_config();
        cfg.media.provider = "fal".into();
        cfg.media.api_key = "key".into();
        cfg.media.poll_max_wait_ms = poll_max_wait_ms;
        Fal::new(cfg)
    }

    /// A 280 s job is normal for the vendors this runtime targets; a poll loop that gives up
    /// at a constant 180 s is the bug this test pins. The deadline is config, and the error
    /// names the key so an operator can raise it without reading the source.
    #[tokio::test]
    async fn a_job_that_outlives_the_deadline_fails_and_names_the_config_key() {
        let base = spawn_status_server(vec![r#"{"status":"IN_QUEUE"}"#; 24]);
        let fal = fal_waiting(700);
        let seen: Arc<std::sync::Mutex<Vec<(u8, String)>>> = Arc::default();
        let sink: ProgressSink = {
            let seen = seen.clone();
            Arc::new(move |percent, note| {
                seen.lock()
                    .expect("progress")
                    .push((percent, note.to_string()));
            })
        };
        let started = std::time::Instant::now();
        let err = fal
            .poll(
                &queued_binding(),
                &format!("{base}/status"),
                &format!("{base}/response"),
                &sink,
            )
            .await
            .unwrap_err();
        let mapped = to_app_error(err);
        assert_eq!(mapped.code(), "media_provider_error");
        let message = mapped.to_string();
        assert!(
            message.contains("did not finish within 700 ms"),
            "{message}"
        );
        assert!(message.contains("media.poll_max_wait_ms"), "{message}");
        assert!(message.contains("fal-ai/kling-video"), "{message}");
        // it stops at the deadline rather than running to some larger implicit ceiling
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        // the progress callback still works while it waits
        let seen = seen.lock().expect("progress");
        assert!(!seen.is_empty());
        assert!(seen
            .iter()
            .all(|(_, note)| note.starts_with("provider:IN_QUEUE")));
        assert!(seen.iter().all(|(percent, _)| *percent <= 95));
    }

    /// The same loop has to return a finished job, so the deadline is a ceiling and not a
    /// timeout that fires on every long call.
    #[tokio::test]
    async fn a_job_that_finishes_inside_the_deadline_returns_its_answer() {
        let base = spawn_status_server(vec![
            r#"{"status":"IN_QUEUE"}"#,
            r#"{"status":"COMPLETED"}"#,
            r#"{"video":{"url":"https://cdn.example/clip.mp4"}}"#,
        ]);
        let fal = fal_waiting(10_000);
        let out = fal
            .poll(
                &queued_binding(),
                &format!("{base}/status"),
                &format!("{base}/response"),
                &silent_sink(),
            )
            .await
            .expect("a finished job is not a timeout");
        assert_eq!(out["video"]["url"], "https://cdn.example/clip.mp4");

        // …and a provider that reports failure is a provider error, not a deadline
        let base = spawn_status_server(vec![r#"{"status":"FAILED","error":"nsfw"}"#]);
        let err = fal
            .poll(
                &queued_binding(),
                &format!("{base}/status"),
                &format!("{base}/response"),
                &silent_sink(),
            )
            .await
            .unwrap_err();
        let message = to_app_error(err).to_string();
        assert!(message.contains("nsfw"), "{message}");
        assert!(!message.contains("poll_max_wait_ms"), "{message}");
    }

    // ── one input, many attachments ────────────────────────────────────────

    /// A `sync` Fal endpoint that records the request body and then serves the generated
    /// file, so the test sees the exact JSON a vendor would receive.
    fn spawn_capture_server() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
        let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let captured = bodies.clone();
        tokio::spawn(async move {
            for request in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut body = Vec::new();
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    if buf.len() >= head_end + 4 + length {
                        body = buf[head_end + 4..head_end + 4 + length].to_vec();
                        break;
                    }
                }
                let (content_type, payload) = if request == 0 {
                    captured
                        .lock()
                        .expect("capture")
                        .push(String::from_utf8_lossy(&body).to_string());
                    (
                        "application/json",
                        format!(r#"{{"images":[{{"url":"http://{addr}/out.png"}}]}}"#),
                    )
                } else {
                    ("image/png", "png!".to_string())
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        (format!("http://{addr}"), bodies)
    }

    fn image_attachment(url: &str) -> Attachment {
        let mut attachment = Attachment::new(Uuid::new_v4(), "image", "image/png");
        attachment.url = Some(url.to_string());
        attachment
    }

    fn sync_binding(base: &str, fields: serde_json::Value) -> ModelBinding {
        serde_json::from_value(json!({
            "capability": "image",
            "provider": "fal",
            "model": "fal-ai/flux-pro/kontext/multi",
            "endpoint": format!("{base}/image"),
            "transport": "sync",
            "auth_header": "",
            "auth_scheme": "",
            "fields": fields,
            "result_paths": ["images.0.url"],
            "unit": "job",
            "price_micros_per_unit": 40000
        }))
        .expect("binding")
    }

    /// Veramo's image-edit case: one semantic input (`image_url`), a list in the vendor's
    /// body (`image_urls`), and every attachment in the order the caller gave them.
    #[tokio::test]
    async fn an_array_field_sends_every_attachment_in_order() {
        let (base, captured) = spawn_capture_server();
        let binding = sync_binding(
            &base,
            json!({ "prompt": "prompt", "image_url": { "name": "image_urls", "array": true } }),
        );
        let cfg = crate::config::test_config();
        let fal = Fal::with_bindings(cfg, vec![binding.clone()]);
        let attachments = vec![
            image_attachment("https://rt.example/1.png"),
            image_attachment("https://rt.example/2.png"),
        ];
        let outcome = fal
            .invoke(
                &binding,
                Invocation {
                    prompt: Some("combine these".into()),
                    image: Some(attachments[0].clone()),
                    attachments,
                    ..Default::default()
                },
                silent_sink(),
            )
            .await
            .expect("the fake vendor answers");
        assert_eq!(outcome.bytes.as_deref(), Some(&b"png!"[..]));

        let sent: Value =
            serde_json::from_str(&captured.lock().expect("capture")[0]).expect("json");
        assert_eq!(
            sent["image_urls"],
            json!(["https://rt.example/1.png", "https://rt.example/2.png"])
        );
        assert!(sent.get("image_url").is_none());
        assert_eq!(sent["prompt"], "combine these");
    }

    /// The same call against a scalar binding: one value, the first — so an old binding
    /// keeps working when a caller happens to send several attachments.
    #[tokio::test]
    async fn a_scalar_field_sends_only_the_first_attachment() {
        let (base, captured) = spawn_capture_server();
        let binding = sync_binding(
            &base,
            json!({ "prompt": "prompt", "image_url": "image_url" }),
        );
        let cfg = crate::config::test_config();
        let fal = Fal::with_bindings(cfg, vec![binding.clone()]);
        let attachments = vec![
            image_attachment("https://rt.example/1.png"),
            image_attachment("https://rt.example/2.png"),
        ];
        fal.invoke(
            &binding,
            Invocation {
                prompt: Some("restyle this".into()),
                image: Some(attachments[0].clone()),
                attachments,
                ..Default::default()
            },
            silent_sink(),
        )
        .await
        .expect("the fake vendor answers");

        let sent: Value =
            serde_json::from_str(&captured.lock().expect("capture")[0]).expect("json");
        assert_eq!(sent["image_url"], "https://rt.example/1.png");
        assert!(sent.get("image_urls").is_none());
    }

    /// `job` is a flat price: one generation, one unit, the binding's price — no length or
    /// character count to multiply by.
    #[tokio::test]
    async fn a_job_unit_bills_exactly_one_of_the_binding_price() {
        let mut binding = ModelBinding::mock_defaults(&crate::config::test_config())
            .into_iter()
            .find(|b| b.capability == "image")
            .expect("mock image binding");
        binding.unit = "job".into();
        binding.price_micros = 250_000;
        let outcome = mock()
            .invoke(
                &binding,
                Invocation {
                    prompt: Some("a still".into()),
                    // A duration must not multiply a per-job price.
                    duration_sec: Some(8),
                    ..Default::default()
                },
                silent_sink(),
            )
            .await
            .expect("the mock answers");
        assert_eq!(outcome.unit, "job");
        assert_eq!(outcome.quantity, 1.0);
        assert_eq!(outcome.cost_micros, 250_000);
        assert_eq!(billed_quantity("job", &Invocation::default()), 1.0);
    }

    /// Most image models on fal bill per output megapixel (`fal-ai/flux/schnell` is
    /// $0.003/MP), and the size is only known once the artifact exists.
    #[tokio::test]
    async fn a_megapixel_unit_bills_the_outputs_own_pixels() {
        let mut binding = ModelBinding::mock_defaults(&crate::config::test_config())
            .into_iter()
            .find(|b| b.capability == "image")
            .expect("mock image binding");
        binding.unit = "megapixel".into();
        binding.price_micros = 3_000;
        let outcome = mock()
            .invoke(
                &binding,
                Invocation {
                    prompt: Some("a still".into()),
                    ..Default::default()
                },
                silent_sink(),
            )
            .await
            .expect("the mock answers");
        // The mock's PNG carries its own size, so the quantity is whatever it produced.
        let pixels =
            f64::from(outcome.width.expect("width")) * f64::from(outcome.height.expect("height"));
        assert!(pixels > 0.0);
        assert!((outcome.quantity - pixels / 1_000_000.0).abs() < 1e-9);
        assert_eq!(
            outcome.cost_micros,
            cost_micros(3_000, pixels / 1_000_000.0)
        );
        // Before the call, and with no size in the request, the estimate assumes 1 MP.
        assert_eq!(billed_quantity("megapixel", &Invocation::default()), 1.0);
    }
}
