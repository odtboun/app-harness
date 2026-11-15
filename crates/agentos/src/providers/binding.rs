//! Model bindings — one declarative descriptor per (provider, model, modality).
//!
//! The runtime does not hardcode a vendor payload anywhere the requirement is "any model,
//! any modality in or out". A provider call is therefore **one executor plus a table**:
//! the binding says where to POST, how the key travels, which JSON field receives the
//! prompt / the video / the image / the audio / the duration, where to read the answer
//! out of the response, and what the call costs per unit (`leftspin-harness/docs/MEDIA.md`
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

/// Which request-body field receives which input. A `None` means the model takes no such
/// input, and the field is omitted — never sent as an empty string, which a provider would
/// read as "here is an empty prompt".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<String>,
    /// video understanding's `detailed_analysis` toggle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detailed: Option<String>,
    /// Literal fields every request carries (e.g. `{"task": "transcribe"}`, or a model
    /// that insists on `"enable_safety_checker": true`).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extras: Map<String, Value>,
}

/// What one request wants to put into the binding's fields.
#[derive(Debug, Clone, Default)]
pub struct BindingInputs<'a> {
    pub prompt: Option<&'a str>,
    pub video_url: Option<&'a str>,
    pub image_url: Option<&'a str>,
    pub audio_url: Option<&'a str>,
    pub duration_sec: Option<u32>,
    pub aspect: Option<&'a str>,
    pub detailed: Option<bool>,
}

/// One (provider, model, capability) in declarative form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelBinding {
    /// `image` | `video` | `video_understanding` | `stt` | `tts` — one capability per
    /// binding, because a single model id cannot serve several operations.
    pub capability: String,
    pub model: String,
    /// Full URL. Defaults to `{media.base_url}/{model}` when omitted, which is Fal's
    /// queue layout; a model hosted elsewhere just states its URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// `queue` (POST a job, poll `status_url`) or `sync` (the POST returns the answer).
    #[serde(default = "default_transport")]
    pub transport: String,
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
    pub price_micros: i64,
}

impl ModelBinding {
    pub fn endpoint(&self, base_url: &str) -> String {
        match &self.endpoint {
            Some(endpoint) if !endpoint.trim().is_empty() => endpoint.clone(),
            _ => format!("{}/{}", base_url.trim_end_matches('/'), self.model),
        }
    }

    pub fn is_queued(&self) -> bool {
        self.transport != TRANSPORT_SYNC
    }

    /// The request body, built from the field map. Keys with no input are omitted.
    pub fn request_body(&self, inputs: &BindingInputs<'_>) -> Value {
        let mut body = Map::new();
        if let (Some(field), Some(prompt)) = (self.fields.prompt.as_deref(), inputs.prompt) {
            body.insert(field.to_string(), json!(prompt));
        }
        for (field, value) in [
            (self.fields.video_url.as_deref(), inputs.video_url),
            (self.fields.image_url.as_deref(), inputs.image_url),
            (self.fields.audio_url.as_deref(), inputs.audio_url),
            (self.fields.aspect.as_deref(), inputs.aspect),
        ] {
            if let (Some(field), Some(value)) = (field, value) {
                body.insert(field.to_string(), json!(value));
            }
        }
        if let (Some(field), Some(seconds)) = (self.fields.duration.as_deref(), inputs.duration_sec)
        {
            body.insert(field.to_string(), json!(seconds));
        }
        if let (Some(field), Some(detailed)) = (self.fields.detailed.as_deref(), inputs.detailed) {
            body.insert(field.to_string(), json!(detailed));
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

    /// The Fal defaults, parameterised by config — the same payloads that used to be
    /// hand-built in `media.rs`, including the two documented model ids.
    pub fn fal_defaults(cfg: &Config) -> Vec<Self> {
        let media = &cfg.media;
        let mut out = Vec::new();
        if !media.model.trim().is_empty() {
            out.push(Self {
                capability: "image".into(),
                model: media.model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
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
                model: media.video_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                // A still reference is image-to-video, a clip reference is video-to-video
                // (Kling / Wan / LTX-2 all take `{prompt, video_url}`).
                fields: FieldMap {
                    prompt: Some("prompt".into()),
                    video_url: Some("video_url".into()),
                    image_url: Some("image_url".into()),
                    duration: Some("duration".into()),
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
                model: media.video_understanding_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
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
                model: media.stt_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    audio_url: Some("audio_url".into()),
                    extras: Map::from_iter([
                        ("task".to_string(), json!("transcribe")),
                        ("diarize".to_string(), json!(false)),
                    ]),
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
                model: media.tts_model.clone(),
                endpoint: None,
                transport: TRANSPORT_QUEUE.into(),
                auth_header: default_auth_header(),
                auth_env: Some("FAL_KEY".into()),
                auth_scheme: default_auth_scheme(),
                fields: FieldMap {
                    prompt: Some("text".into()),
                    extras: Map::from_iter([("output_format".to_string(), json!("wav"))]),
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
            model: model.into(),
            endpoint: Some("mock://local".into()),
            transport: TRANSPORT_SYNC.into(),
            // No key: the mock never leaves the process.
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
            .filter_map(|item| serde_json::from_value(item.clone()).ok())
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
        // Stable output for `leftspin doctor` and a future `GET /v1/models`.
        merged.sort_by(|a, b| a.capability.cmp(&b.capability));
        merged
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
        assert_eq!(v2v["duration"], 4);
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
    fn an_unset_model_is_not_a_binding() {
        let mut cfg = crate::config::test_config();
        cfg.media.video_understanding_model = String::new();
        let bindings = ModelBinding::fal_defaults(&cfg);
        assert!(!bindings
            .iter()
            .any(|b| b.capability == "video_understanding"));
    }
}
