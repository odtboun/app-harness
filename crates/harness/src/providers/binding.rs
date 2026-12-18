//! Model bindings — one declarative descriptor per (provider, model, modality).
//!
//! The runtime does not hardcode a vendor payload anywhere the requirement is "any model,
//! any modality in or out". A provider call is therefore **one executor plus a table**:
//! the binding says where to POST, how the key travels, which JSON field receives the
//! prompt / the video / the image / the audio / the duration, where to read the answer
//! out of the response, and what the call costs per unit (`app-sdk/docs/MEDIA.md`
//! §6, §8).
//!
//! Two shapes ship as defaults, and they are the shapes Fal documents rather than ones
//! invented here:
//!
//! * `fal-ai/video-understanding` — `{video_url, prompt, detailed_analysis}` → `{output}`
//! * `fal-ai/marlin` — same inputs, `{text}` out (hence `result_paths` is a *list*)
//!
//! `ModelBinding::load` merges a JSON array over the defaults, so an operator can point a
//! capability at a different model — or a different vendor's field names — without a
//! rebuild. The list is also what a future `GET /v1/models` reports, which is why it is
//! `Serialize`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::Config;

pub const TRANSPORT_SYNC: &str = "sync";
pub const TRANSPORT_QUEUE: &str = "queue";

fn default_transport() -> String {
    TRANSPORT_QUEUE.into()
}

fn default_auth_header() -> String {
    "Authorization".into()
}

fn default_auth_scheme() -> String {
    "Key".into()
}

/// The capabilities the runtime knows how to execute (`MODEL_BINDINGS.md` §2, §7). A
/// binding may only claim one of these: the vocabulary is what makes
/// `GET /v1/models` and `POST /v1/models/{capability}` two routes rather than a stringly
/// API that fails at the provider.
pub const CAPABILITIES: [&str; 5] = ["image", "video", "video_understanding", "stt", "tts"];

/// The units a provider bills in (`MODEL_BINDINGS.md` §2, MEDIA.md §8). `job` is the
/// per-run unit: a vendor that charges for one generation regardless of length bills
/// `quantity = 1`, which is what a video or audio model with a flat price needs.
pub const UNITS: [&str; 6] = ["image", "megapixel", "second", "minute", "kchar", "job"];

/// One entry in a binding's `fields` map: which request-body field receives a semantic
/// input, and whether that field is a list.
///
/// Two spellings are accepted, because both are in circulation and neither can be
/// removed without breaking configurations that already run:
///
/// ```jsonc
/// "fields": { "image_url": "image_url" }                            // the string form
/// "fields": { "image_url": {"name": "image_urls", "array": true} }  // the array form
/// ```
///
/// The array form exists because an image-edit model takes several references in one
/// field (`{"image_urls": [url1, url2]}`), which is a different shape from "one input,
/// one string" — not a second binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Field {
    Name(String),
    Spec(FieldSpec),
}

/// The object form of a field: the request-body key, and whether it takes a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    /// The request-body key. Usually — but not always — the same as the semantic input.
    pub name: String,
    /// Send every attachment of this input, in order, as a JSON array. `false` is the
    /// documented default: one value, the first.
    #[serde(default)]
    pub array: bool,
}

impl Field {
    pub fn name(&self) -> &str {
        match self {
            Field::Name(name) => name,
            Field::Spec(spec) => &spec.name,
        }
    }

    pub fn is_array(&self) -> bool {
        matches!(self, Field::Spec(spec) if spec.array)
    }
}

impl From<&str> for Field {
    fn from(name: &str) -> Self {
        Field::Name(name.to_string())
    }
}

impl From<String> for Field {
    fn from(name: String) -> Self {
        Field::Name(name)
    }
}

/// Which request-body field receives which input. A `None` means the model takes no such
/// input, and the field is omitted — never sent as an empty string, which a provider would
/// read as "here is an empty prompt".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_url: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<Field>,
    /// video understanding's `detailed_analysis` toggle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detailed: Option<Field>,
    /// Literal fields every request carries (e.g. `{"task": "transcribe"}`, or a model
    /// that insists on `"enable_safety_checker": true`).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extras: Map<String, Value>,
}

impl FieldMap {
    /// Every declared field, for validation.
    fn declared(&self) -> impl Iterator<Item = &Field> {
        [
            self.prompt.as_ref(),
            self.video_url.as_ref(),
            self.image_url.as_ref(),
            self.audio_url.as_ref(),
            self.duration.as_ref(),
            self.aspect.as_ref(),
            self.detailed.as_ref(),
        ]
        .into_iter()
        .flatten()
    }
}

/// What one request wants to put into the binding's fields.
#[derive(Debug, Clone, Default)]
pub struct BindingInputs<'a> {
    pub prompt: Option<&'a str>,
    /// The first value of each modality: what a scalar field gets, and what every call site
    /// that has one input passes.
    pub video_url: Option<&'a str>,
    pub image_url: Option<&'a str>,
    pub audio_url: Option<&'a str>,
    /// Every value of each modality, in the caller's order. An array-shaped field sends
    /// these; a scalar field sends `video_url` / `image_url` / `audio_url` (which is the
    /// first of these) and drops the rest, which is what the contract says it does.
    pub video_urls: &'a [String],
    pub image_urls: &'a [String],
    pub audio_urls: &'a [String],
    pub duration_sec: Option<u32>,
    pub aspect: Option<&'a str>,
    pub detailed: Option<bool>,
}

/// Put one input into the body, in the shape its field declares.
fn put_input(
    body: &mut Map<String, Value>,
    field: Option<&Field>,
    first: Option<&str>,
    all: &[String],
) {
    let Some(field) = field else { return };
    if field.is_array() {
        let mut values: Vec<&str> = all
            .iter()
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .collect();
        if values.is_empty() {
            if let Some(first) = first {
                values.push(first);
            }
        }
        if values.is_empty() {
            return;
        }
        body.insert(field.name().to_string(), json!(values));
    } else if let Some(value) = first.or_else(|| all.first().map(String::as_str)) {
        body.insert(field.name().to_string(), json!(value));
    }
}

/// The documented `auth` object (`MODEL_BINDINGS.md` §2): `{header, scheme, env}`. Accepted
/// beside the flat `auth_header` / `auth_scheme` / `auth_env` fields that `MEDIA_BINDINGS`
/// shipped first, and folded into them on load — one representation at call time.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

/// One (provider, model, capability) in declarative form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelBinding {
    /// `image` | `video` | `video_understanding` | `stt` | `tts` — one capability per
    /// binding, because a single model id cannot serve several operations.
    pub capability: String,
    /// Free label for reporting (`fal`, `openai`, `replicate`, `local`). Empty means
    /// "whatever provider this deployment runs", which is what `GET /v1/models` reports.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    pub model: String,
    /// Full URL. Defaults to `{media.base_url}/{model}` when omitted, which is Fal's
    /// queue layout; a model hosted elsewhere just states its URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// `queue` (POST a job, poll `status_url`) or `sync` (the POST returns the answer).
    #[serde(default = "default_transport")]
    pub transport: String,
    /// The nested `auth` object from §2, when the caller wrote the binding the way the
    /// document does. Folded into the flat fields by `normalise`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthSpec>,
    /// The header the credential travels in. Empty means the endpoint is unauthenticated
    /// (the mock, or a self-hosted model).
    #[serde(default = "default_auth_header")]
    pub auth_header: String,
    /// The environment variable the credential is read from, so the binding can name a
    /// key without the runtime assuming every vendor uses `FAL_KEY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_env: Option<String>,
    /// Prefix in front of the credential in the header value: Fal wants `Key <key>`, an
    /// OpenAI-shaped endpoint wants `Bearer <key>`, a plain `x-api-key` wants nothing.
    #[serde(default = "default_auth_scheme")]
    pub auth_scheme: String,
    #[serde(default)]
    pub fields: FieldMap,
    /// Dotted paths into the response, tried in order: `["output", "text"]` covers
    /// `fal-ai/video-understanding` and `fal-ai/marlin` without two code paths.
    #[serde(default)]
    pub result_paths: Vec<String>,
    /// The unit the provider bills in (`MEDIA.md` §8): image | second | minute | kchar.
    pub unit: String,
    /// Integer micro-USD per unit. No float money anywhere. `price_micros_per_unit` is
    /// accepted as an alias because that is the field name in `MODEL_BINDINGS.md` §2;
    /// the shorter one is what `MEDIA_BINDINGS` already ships.
    #[serde(alias = "price_micros_per_unit")]
    pub price_micros: i64,
}

impl ModelBinding {
    /// Fold the nested `auth` object into the flat fields, so nothing downstream has to
    /// know which spelling the config used.
    pub fn normalise(mut self) -> Self {
        if let Some(auth) = self.auth.take() {
            if let Some(header) = auth.header.filter(|h| !h.trim().is_empty()) {
                self.auth_header = header;
            }
            if let Some(scheme) = auth.scheme {
                self.auth_scheme = scheme;
            }
            if let Some(env) = auth.env.filter(|e| !e.trim().is_empty()) {
                self.auth_env = Some(env);
            }
        }
        self
    }

    pub fn endpoint(&self, base_url: &str) -> String {
        match &self.endpoint {
            Some(endpoint) if !endpoint.trim().is_empty() => endpoint.clone(),
            _ => format!("{}/{}", base_url.trim_end_matches('/'), self.model),
        }
    }

    pub fn is_queued(&self) -> bool {
        self.transport != TRANSPORT_SYNC
    }

    /// The request body, built from the field map. Keys with no input are omitted, and an
    /// array-shaped field receives every value of its input in order.
    pub fn request_body(&self, inputs: &BindingInputs<'_>) -> Value {
        let mut body = Map::new();
        if let (Some(field), Some(prompt)) = (self.fields.prompt.as_ref(), inputs.prompt) {
            body.insert(field.name().to_string(), json!(prompt));
        }
        put_input(
            &mut body,
            self.fields.video_url.as_ref(),
            inputs.video_url,
            inputs.video_urls,
        );
        put_input(
            &mut body,
            self.fields.image_url.as_ref(),
            inputs.image_url,
            inputs.image_urls,
        );
        put_input(
            &mut body,
            self.fields.audio_url.as_ref(),
            inputs.audio_url,
            inputs.audio_urls,
        );
        if let (Some(field), Some(aspect)) = (self.fields.aspect.as_ref(), inputs.aspect) {
            body.insert(field.name().to_string(), json!(aspect));
        }
        if let (Some(field), Some(seconds)) = (self.fields.duration.as_ref(), inputs.duration_sec) {
            body.insert(field.name().to_string(), json!(seconds));
        }
        if let (Some(field), Some(detailed)) = (self.fields.detailed.as_ref(), inputs.detailed) {
            body.insert(field.name().to_string(), json!(detailed));
        }
        for (key, value) in &self.fields.extras {
            body.insert(key.clone(), value.clone());
        }
        Value::Object(body)
    }

    /// The first result path that resolves to a string: text for understanding, a URL for
    /// generation. `None` means the provider answered in a shape this binding does not
    /// describe, which the caller must treat as a provider error rather than an empty
    /// answer.
    pub fn result(&self, response: &Value) -> Option<String> {
        self.result_paths.iter().find_map(|path| {
            get_path(response, path)
                .and_then(|v| v.as_str())
                .map(String::from)
        })
    }

    /// The first result path that resolves, with the path that won. A generation result
    /// carries its dimensions beside the url (`images.0.width` beside `images.0.url`), so
    /// knowing which path answered is what lets the artifact record a size it did not
    /// invent.
    pub fn result_with_path(&self, response: &Value) -> Option<(String, String)> {
        self.result_paths.iter().find_map(|path| {
            get_path(response, path)
                .and_then(|v| v.as_str())
                .map(|value| (path.clone(), value.to_string()))
        })
    }

    /// The provider label to report: the binding's own, or the deployment's.
    pub fn provider_or<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.provider.trim().is_empty() {
            fallback
        } else {
            self.provider.trim()
        }
    }

    /// Why this binding cannot run right now, in the words `GET /v1/models` reports
    /// (`MODEL_BINDINGS.md` §5). **Never contains a credential** — only the name of the
    /// environment variable the key is read from, so a deployment can always say what it
    /// can do without leaking what it holds.
    pub fn unavailable(&self, cfg: &Config) -> Option<String> {
        if self.model.trim().is_empty() {
            return Some("no model id configured".into());
        }
        if self.transport != TRANSPORT_SYNC && self.transport != TRANSPORT_QUEUE {
            return Some(format!(
                "transport '{}' is not implemented (sync|queue)",
                self.transport
            ));
        }
        if !UNITS.contains(&self.unit.as_str()) {
            return Some(format!(
                "unit '{}' is not a unit a provider bills in ({UNITS:?})",
                self.unit
            ));
        }
        // The mock never leaves the process, so it needs no credential.
        if self
            .endpoint
            .as_deref()
            .map(|e| e.trim_start().starts_with("mock://"))
            .unwrap_or(false)
        {
            return None;
        }
        let env = self
            .auth_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        match env {
            // An endpoint that authenticates by nothing is available by construction.
            None => None,
            Some(name) => {
                let set = std::env::var(name)
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);
                // The executor falls back to the provider key in config when the named
                // variable is absent, so "available" has to mean the same thing here.
                let fallback = !cfg.media.api_key.trim().is_empty();
                if set || fallback {
                    None
                } else {
                    Some(format!("credential {name} is not set"))
                }
            }
        }
    }

    /// Availability when the app may hold its own provider key: a missing-credential
    /// reason is satisfied by an app-level key (BYOK); every other reason still applies.
    pub fn unavailable_with_key(&self, cfg: &Config, app_has_key: bool) -> Option<String> {
        match self.unavailable(cfg) {
            Some(reason) if app_has_key && reason.starts_with("credential") => None,
            other => other,
        }
    }

    /// Strict at save (`MODEL_BINDINGS.md` §6): a binding that cannot be executed is
    /// rejected here, with a message a caller can act on, instead of becoming a run that
    /// dies at its first step.
    pub fn validate(&self) -> Result<(), String> {
        if !CAPABILITIES.contains(&self.capability.as_str()) {
            return Err(format!(
                "capability '{}' is not one of {CAPABILITIES:?}",
                self.capability
            ));
        }
        if self.model.trim().is_empty() {
            return Err("model is required".into());
        }
        if self.transport != TRANSPORT_SYNC && self.transport != TRANSPORT_QUEUE {
            return Err(format!(
                "transport '{}' is not implemented (sync|queue)",
                self.transport
            ));
        }
        if !UNITS.contains(&self.unit.as_str()) {
            return Err(format!("unit '{}' is not one of {UNITS:?}", self.unit));
        }
        if self.price_micros < 0 {
            return Err("price_micros_per_unit must be >= 0".into());
        }
        // A field that names nothing would silently drop its input, and an array field with
        // an empty name would post to a key the provider never reads.
        for field in self.fields.declared() {
            if field.name().trim().is_empty() {
                return Err(
                    "fields.*.name cannot be empty; it is the request-body key the input is \
                     sent under"
                        .into(),
                );
            }
        }
        if self.result_paths.is_empty() {
            return Err(
                "result_paths is required: it is how the answer is read out of the response".into(),
            );
        }
        if self.result_paths.iter().any(|path| path.trim().is_empty()) {
            return Err("result_paths cannot contain an empty path".into());
        }
        if let Some(endpoint) = self.endpoint.as_deref().map(str::trim) {
            if !(endpoint.is_empty()
                || endpoint.starts_with("http://")
                || endpoint.starts_with("https://")
                || endpoint.starts_with("mock://"))
            {
                return Err(format!(
                    "endpoint '{endpoint}' must be an absolute http(s) url"
                ));
            }
        }
        if let Some(env) = self.auth_env.as_deref() {
            let env = env.trim();
            if env.is_empty() {
                return Err(
                    "auth.env cannot be empty; omit it for an unauthenticated endpoint".into(),
                );
            }
            if !env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(format!(
                    "auth.env '{env}' is not an environment variable name"
                ));
            }
            if self.auth_header.trim().is_empty() {
                return Err(format!(
                    "auth.header is empty but auth.env names {env}; the key would be sent nowhere"
                ));
            }
        }
        Ok(())
    }

    /// The Fal defaults, parameterised by config — the same payloads that used to be
    /// hand-built in `media.rs`, including the two documented model ids.
    pub fn fal_defaults(cfg: &Config) -> Vec<Self> {
        let media = &cfg.media;
        let mut out = Vec::new();
        if !media.model.trim().is_empty() {
            out.push(Self {
                capability: "image".into(),
                provider: "fal".into(),
                model: media.model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth: None,
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    prompt: Some("prompt".into()),
                    image_url: Some("image_url".into()),
                    ..Default::default()
                },
                result_paths: vec!["images.0.url".into()],
                unit: "image".into(),
                price_micros: media.price_micros_per_image,
            });
        }
        if !media.video_model.trim().is_empty() {
            out.push(Self {
                capability: "video".into(),
                provider: "fal".into(),
                model: media.video_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth: None,
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                // A still reference is image-to-video, a clip reference is video-to-video
                // (Kling / Wan / LTX-2 all take `{prompt, video_url}`).
                // `duration` is deliberately not sent by default: current models disagree
                // on the field (and some like Wan have none). Models that need it are a
                // `MEDIA_BINDINGS` override away, without a rebuild.
                fields: FieldMap {
                    prompt: Some("prompt".into()),
                    video_url: Some("video_url".into()),
                    image_url: Some("image_url".into()),
                    aspect: Some("aspect_ratio".into()),
                    ..Default::default()
                },
                result_paths: vec!["video.url".into(), "output.url".into()],
                unit: "second".into(),
                price_micros: media.price_micros_per_second,
            });
        }
        if !media.video_understanding_model.trim().is_empty() {
            out.push(Self {
                capability: "video_understanding".into(),
                provider: "fal".into(),
                model: media.video_understanding_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth: None,
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    prompt: Some("prompt".into()),
                    video_url: Some("video_url".into()),
                    detailed: Some("detailed_analysis".into()),
                    ..Default::default()
                },
                // `{output}` for fal-ai/video-understanding, `{text}` for fal-ai/marlin.
                result_paths: vec!["output".into(), "text".into()],
                unit: "second".into(),
                price_micros: media.price_micros_per_second_understanding,
            });
        }
        if !media.stt_model.trim().is_empty() {
            out.push(Self {
                capability: "stt".into(),
                provider: "fal".into(),
                model: media.stt_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth: None,
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    audio_url: Some("audio_url".into()),
                    extras: Map::from_iter([("task".to_string(), json!("transcribe"))]),
                    ..Default::default()
                },
                result_paths: vec!["text".into(), "transcription".into()],
                unit: "minute".into(),
                price_micros: media.price_micros_per_minute,
            });
        }
        if !media.tts_model.trim().is_empty() {
            out.push(Self {
                capability: "tts".into(),
                provider: "fal".into(),
                model: media.tts_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth: None,
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    prompt: Some("text".into()),
                    // MiniMax Speech `OutputFormatEnum` is url|hex (default hex). `url`
                    // returns the audio file the runtime downloads and stores.
                    extras: Map::from_iter([("output_format".to_string(), json!("url"))]),
                    ..Default::default()
                },
                result_paths: vec!["audio.url".into(), "audio_url".into()],
                unit: "kchar".into(),
                price_micros: media.price_micros_per_kchar,
            });
        }
        out
    }

    /// The mock's bindings, so a `GET /v1/models` reports what works offline too.
    pub fn mock_defaults(cfg: &Config) -> Vec<Self> {
        let media = &cfg.media;
        [
            (
                "image",
                "mock-abstract-v1",
                "image",
                media.price_micros_per_image,
            ),
            (
                "video",
                "mock-clip-gif-v1",
                "second",
                media.price_micros_per_second,
            ),
            (
                "video_understanding",
                "mock-video-understanding-v1",
                "second",
                media.price_micros_per_second_understanding,
            ),
            (
                "stt",
                "mock-stt-v1",
                "minute",
                media.price_micros_per_minute,
            ),
            ("tts", "mock-tts-v1", "kchar", media.price_micros_per_kchar),
        ]
        .into_iter()
        .map(|(capability, model, unit, price_micros)| Self {
            capability: capability.into(),
            provider: "mock".into(),
            model: model.into(),
            endpoint: Some("mock://local".into()),
            transport: TRANSPORT_SYNC.into(),
            // No key: the mock never leaves the process.
            auth: None,
            auth_header: String::new(),
            auth_env: None,
            auth_scheme: String::new(),
            fields: FieldMap::default(),
            result_paths: Vec::new(),
            unit: unit.into(),
            price_micros,
        })
        .collect()
    }

    /// Merge a JSON array over the defaults, matched by `capability`: a supplied binding
    /// replaces the default for that capability wholesale (a field-by-field merge would
    /// make "which field gets the prompt" depend on a default you cannot see).
    pub fn load(defaults: Vec<Self>, overrides: Option<&Value>) -> Vec<Self> {
        let Some(Value::Array(items)) = overrides else {
            return defaults;
        };
        let parsed: Vec<Self> = items
            .iter()
            .filter_map(|item| match serde_json::from_value::<Self>(item.clone()) {
                Ok(binding) => Some(binding.normalise()),
                Err(err) => {
                    // Forgiving at boot (`MODEL_BINDINGS.md` §6): a binding this build
                    // cannot read is reported and skipped, not a reason to refuse to
                    // start. Saving one is strict — `validate_overrides`.
                    tracing::warn!(error = %err, "skipping a model binding that does not parse");
                    None
                }
            })
            .collect();
        let mut merged: Vec<Self> = parsed.clone();
        for binding in defaults {
            if !merged.iter().any(|m| m.capability == binding.capability)
                && !binding.model.trim().is_empty()
            {
                merged.push(binding);
            }
        }
        merged.retain(|binding| !binding.model.trim().is_empty());
        // Stable output for `harness doctor` and a future `GET /v1/models`.
        merged.sort_by(|a, b| a.capability.cmp(&b.capability));
        merged
    }

    /// The table one app sees: the deployment's bindings with the app's `config.models`
    /// merged over them by capability (`MODEL_BINDINGS.md` §6). This is the only place
    /// that merge happens — `GET /v1/models`, `POST /v1/models/{capability}` and the
    /// `model_call` workflow all call it, so "what would run" and "what ran" cannot
    /// disagree.
    pub fn for_app(deployment: Vec<Self>, app_cfg: &Value) -> Vec<Self> {
        Self::load(deployment, app_cfg.pointer("/models"))
    }

    /// `config.models` as an app posts it. Strict at save: a binding that cannot be
    /// executed is rejected here rather than discovered on the first user request.
    pub fn validate_overrides(value: &Value) -> Result<Vec<Self>, String> {
        let items = match value {
            Value::Null => return Ok(Vec::new()),
            Value::Array(items) => items,
            // `config.models` was already taken: `workflows::route_model` reads
            // `models.default` as the chat model id, and seeded apps carry it. That object
            // shape is not a binding table, so it means "no override" — but a *typo* in a
            // binding is still a mistake worth naming, hence the key check.
            Value::Object(map) => {
                if let Some(key) = map.keys().find(|key| !matches!(key.as_str(), "default")) {
                    return Err(format!(
                        "config.models is an object with '{key}'; bindings are an array of \
                         binding objects, and the only object shape this key accepts is the \
                         legacy {{\"default\": \"<chat model id>\"}}"
                    ));
                }
                if let Some(default) = map.get("default") {
                    if !default.is_string() {
                        return Err("config.models.default must be a model id string".into());
                    }
                }
                return Ok(Vec::new());
            }
            _ => return Err("config.models must be an array of bindings".into()),
        };
        let mut out: Vec<Self> = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let binding: Self = serde_json::from_value::<Self>(item.clone())
                .map_err(|e| format!("config.models[{index}]: {e}"))?
                .normalise();
            binding
                .validate()
                .map_err(|e| format!("config.models[{index}]: {e}"))?;
            if out.iter().any(|b| b.capability == binding.capability) {
                return Err(format!(
                    "config.models[{index}]: capability '{}' is declared twice — one binding per \
                     capability",
                    binding.capability
                ));
            }
            out.push(binding);
        }
        Ok(out)
    }
}

/// `video.url`, `images.0.url` — a dotted path with array indices, which is all the
/// response shapes in scope need and is readable in a config file.
pub fn get_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = match current {
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => current.get(segment)?,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fal() -> Vec<ModelBinding> {
        let mut cfg = crate::config::test_config();
        cfg.media.model = "fal-ai/flux/schnell".into();
        cfg.media.video_model = "fal-ai/kling-video/v1.6/pro/text-to-video".into();
        ModelBinding::fal_defaults(&cfg)
    }

    #[test]
    fn the_video_understanding_body_is_exactly_the_documented_shape() {
        let bindings = fal();
        let binding = bindings
            .iter()
            .find(|b| b.capability == "video_understanding")
            .unwrap();
        assert_eq!(binding.model, "fal-ai/video-understanding");
        let body = binding.request_body(&BindingInputs {
            prompt: Some("what happens at the end?"),
            video_url: Some("https://rt.example/v1/artifacts/1"),
            detailed: Some(true),
            ..Default::default()
        });
        assert_eq!(body["video_url"], "https://rt.example/v1/artifacts/1");
        assert_eq!(body["prompt"], "what happens at the end?");
        assert_eq!(body["detailed_analysis"], true);
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(keys, ["detailed_analysis", "prompt", "video_url"]);
    }

    #[test]
    fn both_documented_result_shapes_are_read_by_one_binding() {
        let bindings = fal();
        let binding = bindings
            .iter()
            .find(|b| b.capability == "video_understanding")
            .unwrap();
        // fal-ai/video-understanding
        assert_eq!(
            binding.result(&json!({ "output": "a cat crosses the frame" })),
            Some("a cat crosses the frame".into())
        );
        // fal-ai/marlin
        assert_eq!(
            binding.result(&json!({ "scene": "kitchen", "events": [], "text": "a cat sits" })),
            Some("a cat sits".into())
        );
        assert_eq!(binding.result(&json!({ "unexpected": 1 })), None);
    }

    #[test]
    fn a_video_reference_maps_to_video_url_not_image_url() {
        let bindings = fal();
        let binding = bindings.iter().find(|b| b.capability == "video").unwrap();
        assert_eq!(
            binding.endpoint("https://queue.fal.run"),
            "https://queue.fal.run/fal-ai/kling-video/v1.6/pro/text-to-video"
        );
        let v2v = binding.request_body(&BindingInputs {
            prompt: Some("make it dusk"),
            video_url: Some("https://rt.example/clip.mp4"),
            duration_sec: Some(4),
            aspect: Some("16:9"),
            ..Default::default()
        });
        assert_eq!(v2v["video_url"], "https://rt.example/clip.mp4");
        assert!(v2v.get("image_url").is_none());
        // `duration` is not sent by default: model schemas disagree (Wan has no duration
        // field at all). A binding override can add it back for models that require it.
        assert!(v2v.get("duration").is_none());
        assert_eq!(v2v["aspect_ratio"], "16:9");
        assert_eq!(
            binding.result(&json!({ "video": { "url": "https://cdn/x.mp4" } })),
            Some("https://cdn/x.mp4".into())
        );
    }

    #[test]
    fn an_override_replaces_one_capability_and_leaves_the_rest() {
        let defaults = fal();
        let overrides = json!([{
            "capability": "video_understanding",
            "model": "fal-ai/marlin",
            "fields": { "prompt": "prompt", "video_url": "video_url" },
            "result_paths": ["text"],
            "unit": "second",
            "price_micros": 500
        }]);
        let merged = ModelBinding::load(defaults, Some(&overrides));
        let understanding = merged
            .iter()
            .find(|b| b.capability == "video_understanding")
            .unwrap();
        assert_eq!(understanding.model, "fal-ai/marlin");
        assert_eq!(understanding.price_micros, 500);
        // transport and auth fall back to the defaults of the struct, not of the loader
        assert_eq!(understanding.transport, TRANSPORT_QUEUE);
        assert!(merged.iter().any(|b| b.capability == "video"));
        assert!(merged.iter().any(|b| b.capability == "image"));
    }

    #[test]
    fn the_documented_binding_shape_parses_field_for_field() {
        // Copied from MODEL_BINDINGS.md §2: `provider` and `price_micros_per_unit` are the
        // names in the contract, and the runtime has to accept them as written.
        let value = json!({
            "capability": "video_understanding",
            "provider": "fal",
            "model": "fal-ai/video-understanding",
            "endpoint": "https://queue.fal.run/fal-ai/video-understanding",
            "transport": "queue",
            "auth": { "header": "Authorization", "scheme": "Key", "env": "FAL_KEY" },
            "fields": { "prompt": "prompt", "video_url": "video_url", "detailed": "detailed_analysis" },
            "result_paths": ["output", "text"],
            "unit": "second",
            "price_micros_per_unit": 2000
        });
        // `auth` is a nested object in the doc; accept both shapes so a copied row works.
        let flat = json!({
            "capability": "video_understanding",
            "provider": "fal",
            "model": "fal-ai/video-understanding",
            "endpoint": "https://queue.fal.run/fal-ai/video-understanding",
            "transport": "queue",
            "auth_header": "Authorization",
            "auth_scheme": "Key",
            "auth_env": "FAL_KEY",
            "fields": { "prompt": "prompt", "video_url": "video_url", "detailed": "detailed_analysis" },
            "result_paths": ["output", "text"],
            "unit": "second",
            "price_micros_per_unit": 2000
        });
        for candidate in [flat, value] {
            let binding: ModelBinding = serde_json::from_value::<ModelBinding>(candidate)
                .unwrap()
                .normalise();
            // both spellings end up as the same credential declaration
            assert_eq!(binding.auth_env.as_deref(), Some("FAL_KEY"));
            assert_eq!(binding.auth_header, "Authorization");
            assert_eq!(binding.auth_scheme, "Key");
            assert_eq!(binding.provider, "fal");
            assert_eq!(binding.price_micros, 2_000);
            assert_eq!(binding.unit, "second");
            assert_eq!(binding.transport, TRANSPORT_QUEUE);
            binding.validate().unwrap();
            let body = binding.request_body(&BindingInputs {
                prompt: Some("what happens?"),
                video_url: Some("https://rt.example/clip"),
                ..Default::default()
            });
            assert_eq!(body["video_url"], "https://rt.example/clip");
            assert_eq!(
                binding.result(&json!({ "output": "a cat" })),
                Some("a cat".into())
            );
        }
    }

    #[test]
    fn a_binding_without_its_key_is_unavailable_and_names_only_the_variable() {
        let mut cfg = crate::config::test_config();
        cfg.media.api_key = String::new();
        let mut binding = fal()
            .into_iter()
            .find(|b| b.capability == "video_understanding")
            .unwrap();
        binding.auth_env = Some("HARNESS_TEST_KEY_THAT_IS_NOT_SET".into());
        let reason = binding
            .unavailable(&cfg)
            .expect("unavailable without a key");
        assert!(
            reason.contains("HARNESS_TEST_KEY_THAT_IS_NOT_SET"),
            "{reason}"
        );
        // the reason is a name, never a value
        assert!(!reason.contains("Key "), "{reason}");

        // with the deployment key present the same binding reports available, because that
        // is the credential the executor would actually send
        cfg.media.api_key = "some-key".into();
        assert_eq!(binding.unavailable(&cfg), None);

        // an unauthenticated mock endpoint needs nothing at all
        let mock = ModelBinding::mock_defaults(&cfg);
        assert!(mock.iter().all(|b| b.unavailable(&cfg).is_none()));
    }

    #[test]
    fn a_transport_or_unit_nobody_implements_is_unavailable_not_a_panic() {
        let cfg = crate::config::test_config();
        let mut binding = fal().pop().unwrap();
        binding.transport = "websocket".into();
        let reason = binding.unavailable(&cfg).unwrap();
        assert!(reason.contains("websocket"), "{reason}");
        binding.transport = TRANSPORT_QUEUE.into();
        binding.unit = "token".into();
        let reason = binding.unavailable(&cfg).unwrap();
        assert!(reason.contains("token"), "{reason}");
    }

    #[test]
    fn an_override_that_cannot_be_executed_is_rejected_at_save() {
        let ok = json!([{
            "capability": "image",
            "model": "fal-ai/flux/dev",
            "transport": "sync",
            "fields": { "prompt": "prompt", "image_url": "image_url" },
            "result_paths": ["images.0.url"],
            "unit": "image",
            "price_micros_per_unit": 9000
        }]);
        ModelBinding::validate_overrides(&ok).unwrap();

        // an unknown capability is not a row this runtime can execute
        let mut bad = ok.clone();
        bad[0]["capability"] = json!("hologram");
        let error = ModelBinding::validate_overrides(&bad).unwrap_err();
        assert!(error.contains("capability"), "{error}");
        assert!(error.contains("config.models[0]"), "{error}");

        // a binding that does not say where the answer is cannot be executed
        let mut bad = ok.clone();
        bad[0].as_object_mut().unwrap().remove("result_paths");
        let error = ModelBinding::validate_overrides(&bad).unwrap_err();
        assert!(error.contains("result_paths"), "{error}");

        // a unit no provider bills in would produce a cost nobody can reconcile
        let mut bad = ok.clone();
        bad[0]["unit"] = json!("token");
        assert!(ModelBinding::validate_overrides(&bad)
            .unwrap_err()
            .contains("unit"));

        // one binding per capability, or "which model ran" stops being answerable
        let bad = json!([ok[0].clone(), ok[0].clone()]);
        let error = ModelBinding::validate_overrides(&bad).unwrap_err();
        assert!(error.contains("twice"), "{error}");
        // the legacy chat-routing object is not a binding table, and stays legal
        assert_eq!(
            ModelBinding::validate_overrides(&json!({ "default": "anthropic/claude-3.5-haiku" }))
                .unwrap()
                .len(),
            0
        );
        // …but a binding written as an object is a mistake worth naming
        assert!(
            ModelBinding::validate_overrides(&json!({ "image": { "model": "x" } }))
                .unwrap_err()
                .contains("array")
        );
        assert!(ModelBinding::validate_overrides(&json!(true)).is_err());
        assert_eq!(
            ModelBinding::validate_overrides(&Value::Null)
                .unwrap()
                .len(),
            0
        );

        // and a relative endpoint is a config error, not a 404 at runtime
        let mut bad = ok;
        bad[0]["endpoint"] = json!("queue.fal.run/x");
        assert!(ModelBinding::validate_overrides(&bad)
            .unwrap_err()
            .contains("absolute"));
    }

    #[test]
    fn an_app_override_wins_by_capability_over_the_deployment_table() {
        let deployment = fal();
        let app_cfg = json!({ "models": [{
            "capability": "image",
            "provider": "mock",
            "model": "mock-abstract-v2",
            "endpoint": "mock://local",
            "transport": "sync",
            "fields": { "prompt": "prompt" },
            "result_paths": ["images.0.url"],
            "unit": "image",
            "price_micros_per_unit": 7000
        }] });
        let merged = ModelBinding::for_app(deployment, &app_cfg);
        let image = merged.iter().find(|b| b.capability == "image").unwrap();
        assert_eq!(image.model, "mock-abstract-v2");
        assert_eq!(image.price_micros, 7_000);
        assert_eq!(image.provider, "mock");
        // everything the app did not override is still the deployment's
        assert!(merged.iter().any(|b| b.capability == "video_understanding"));
        assert_eq!(
            ModelBinding::for_app(
                ModelBinding::fal_defaults(&crate::config::test_config()),
                &json!({})
            )
            .len(),
            ModelBinding::fal_defaults(&crate::config::test_config()).len()
        );
    }

    #[test]
    fn an_unset_model_is_not_a_binding() {
        let mut cfg = crate::config::test_config();
        cfg.media.video_understanding_model = String::new();
        let bindings = ModelBinding::fal_defaults(&cfg);
        assert!(!bindings
            .iter()
            .any(|b| b.capability == "video_understanding"));
    }

    #[test]
    fn an_array_field_sends_every_value_in_order() {
        // The form an image-edit model needs: one semantic input, a list in the body.
        let binding: ModelBinding = serde_json::from_value(json!({
            "capability": "image",
            "provider": "fal",
            "model": "fal-ai/flux-pro/kontext/multi",
            "fields": { "prompt": "prompt", "image_url": { "name": "image_urls", "array": true } },
            "result_paths": ["images.0.url"],
            "unit": "job",
            "price_micros_per_unit": 40000
        }))
        .unwrap();
        binding.validate().unwrap();

        let urls: Vec<String> = vec![
            "https://rt.example/a.png".to_string(),
            "https://rt.example/b.png".to_string(),
        ];
        let body = binding.request_body(&BindingInputs {
            prompt: Some("combine these two"),
            image_url: Some("https://rt.example/a.png"),
            image_urls: &urls,
            ..Default::default()
        });
        assert_eq!(
            body["image_urls"],
            json!(["https://rt.example/a.png", "https://rt.example/b.png"])
        );
        // the semantic name is not also sent as a scalar
        assert!(body.get("image_url").is_none());

        // one attachment still arrives as a one-element array — the field *is* a list
        let one: Vec<String> = vec!["https://rt.example/a.png".to_string()];
        let body = binding.request_body(&BindingInputs {
            prompt: Some("restyle"),
            image_urls: &one,
            ..Default::default()
        });
        assert_eq!(body["image_urls"], json!(["https://rt.example/a.png"]));

        // no input at all omits the field: never an empty array
        let body = binding.request_body(&BindingInputs {
            prompt: Some("a harbour"),
            ..Default::default()
        });
        assert!(body.get("image_urls").is_none());
    }

    #[test]
    fn a_scalar_field_takes_the_first_of_many_and_ignores_the_rest() {
        let bindings = fal();
        let binding = bindings.iter().find(|b| b.capability == "image").unwrap();
        let urls: Vec<String> = vec![
            "https://rt.example/a.png".to_string(),
            "https://rt.example/b.png".to_string(),
        ];
        let body = binding.request_body(&BindingInputs {
            prompt: Some("restyle"),
            image_url: Some("https://rt.example/a.png"),
            image_urls: &urls,
            ..Default::default()
        });
        assert_eq!(body["image_url"], "https://rt.example/a.png");
        assert!(body.get("image_urls").is_none());
    }

    #[test]
    fn the_seeded_string_form_parses_to_a_name_and_serialises_back_as_one() {
        // Existing bindings (and every `MEDIA_BINDINGS` in the wild) use the flat string.
        // They have to keep parsing, and have to keep *reporting* that way, or a config echo
        // would change shape under an operator.
        let value = json!({
            "capability": "video",
            "model": "fal-ai/kling-video/v1.6/pro/text-to-video",
            "fields": { "prompt": "prompt", "video_url": "video_url", "image_url": "image_url" },
            "result_paths": ["video.url"],
            "unit": "second",
            "price_micros_per_unit": 40000
        });
        let binding: ModelBinding = serde_json::from_value(value).unwrap();
        assert_eq!(binding.fields.prompt, Some(Field::Name("prompt".into())));
        assert!(!binding.fields.video_url.as_ref().unwrap().is_array());
        let round_trip = serde_json::to_value(&binding).unwrap();
        assert_eq!(round_trip["fields"]["video_url"], json!("video_url"));
        assert_eq!(round_trip["fields"]["image_url"], json!("image_url"));
        // …and the object form round-trips as an object
        let object: ModelBinding = serde_json::from_value(json!({
            "capability": "image",
            "model": "fal-ai/flux-pro/kontext/multi",
            "fields": { "image_url": { "name": "image_urls", "array": true } },
            "result_paths": ["images.0.url"],
            "unit": "image",
            "price_micros": 40000
        }))
        .unwrap();
        assert!(object.fields.image_url.as_ref().unwrap().is_array());
        assert_eq!(
            serde_json::to_value(&object).unwrap()["fields"]["image_url"],
            json!({ "name": "image_urls", "array": true })
        );
        // `{"name": "x"}` alone is a scalar, which is the documented default
        let scalar: Field = serde_json::from_value(json!({ "name": "image_url" })).unwrap();
        assert!(!scalar.is_array());
    }

    #[test]
    fn job_is_a_unit_a_provider_bills_in() {
        // A flat-price video/audio model: one generation, one price.
        let mut binding = fal().pop().unwrap();
        binding.unit = "job".into();
        binding.validate().unwrap();
        assert_eq!(
            binding.unavailable(&{
                let mut cfg = crate::config::test_config();
                cfg.media.api_key = "k".into();
                cfg
            }),
            None
        );
        // and an unknown unit is still refused at save
        binding.unit = "generation".into();
        assert!(binding.validate().unwrap_err().contains("generation"));
    }

    #[test]
    fn a_field_that_names_nothing_is_rejected_at_save() {
        let mut binding = fal().pop().unwrap();
        binding.fields.image_url = Some(Field::Spec(FieldSpec {
            name: "  ".into(),
            array: true,
        }));
        let error = binding.validate().unwrap_err();
        assert!(error.contains("fields"), "{error}");
    }
}
