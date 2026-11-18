use async_trait::async_trait;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::attachment::Attachment;
use crate::config::Config;
use crate::providers::media::MediaError;

/// One content part of a message: `MEDIA.md` §3, exactly.
///
/// `{"type":"text","text":"…"}` or `{"type":"attachment","ref":"<attachment id>"}`.
/// Adapters resolve a `ref` to a provider-native part; a ref with no attachment in the
/// request is `media_invalid` and fails before the provider call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Attachment {
        #[serde(rename = "ref")]
        reference: String,
    },
}

impl ContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
    pub fn attachment(id: impl ToString) -> Self {
        Self::Attachment {
            reference: id.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Msg {
    pub role: String,
    pub content: String,
    /// Empty for a plain text message, and skipped on the wire so a text-only request
    /// serialises **byte for byte** as it did before media existed (the cache key and
    /// every already-cached answer depend on that).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContentPart>,
}

impl Msg {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            parts: Vec::new(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            parts: Vec::new(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            parts: Vec::new(),
        }
    }
    /// A user turn that carries media: `content` stays the plain text (and the tail
    /// block), `parts` is what rides in the provider's native field.
    pub fn user_with_parts(content: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            parts,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub model: String,
    pub messages: Vec<Msg>,
    pub temperature: f32,
    pub max_tokens: u32,
    pub json_mode: bool,
    /// Logical task name — used by the mock provider and by cost routing.
    pub task: String,
    /// The resolved attachments referenced by content parts on the user turn. Bytes
    /// live here, never in the journal or the prefix (MEDIA.md §10.2).
    pub attachments: Vec<Attachment>,
}

impl LlmRequest {
    pub fn with_attachments(mut self, attachments: Vec<Attachment>) -> Self {
        self.attachments = attachments;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmOutput {
    pub text: String,
    /// Input tokens **excluding** the cached ones. Providers disagree about whether
    /// `prompt_tokens` includes cached tokens (OpenAI: it does), so the adapter
    /// normalises: `tokens_in`, `cache_read_tokens` and `cache_write_tokens` are
    /// disjoint. Getting this wrong double-charges every cached request.
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_micros: i64,
    pub model: String,
    pub provider: String,
    /// True when the answer came from the exact-response cache (cost is zero).
    #[serde(default)]
    pub cached: bool,
    /// Input tokens served from the provider's prefix cache.
    #[serde(default)]
    pub cache_read_tokens: i64,
    /// Input tokens written into the provider's cache (Anthropic-style providers).
    #[serde(default)]
    pub cache_write_tokens: i64,
}

pub type DeltaSink = Arc<dyn Fn(&str) + Send + Sync>;

#[async_trait]
pub trait Llm: Send + Sync {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput>;
    fn provider_name(&self) -> &'static str;
}

// ────────────────────────────── OpenRouter ─────────────────────────────────

pub struct OpenRouter {
    client: reqwest::Client,
    cfg: Config,
}

impl OpenRouter {
    pub fn new(cfg: Config) -> Self {
        let client = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(120))
            .build()
            .expect("http client");
        Self { client, cfg }
    }
}

fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// Audio formats the OpenAI-compatible `input_audio` part understands, from the mime
/// type in the allowlist. An unknown one fails closed rather than being guessed.
fn audio_format(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/wav" => Some("wav"),
        "audio/mpeg" => Some("mp3"),
        "audio/mp4" => Some("mp4"),
        "audio/ogg" => Some("ogg"),
        _ => None,
    }
}

/// Build the provider's `messages` array.
///
/// Two shapes, and the difference matters:
///
/// * **no content parts** — `{"role": …, "content": "<string>"}`. Byte-identical to what
///   this adapter sent before media existed, which is what keeps every cached answer
///   valid and is asserted by `text_only_messages_serialise_exactly_as_before`;
/// * **content parts** — `content` becomes an array of `text` / `image_url` /
///   `input_audio` parts. A `ref` that resolves to nothing is `media_invalid`; a video
///   (or an audio mime the provider cannot take) is `media_unsupported`. Both are raised
///   here, before the HTTP request, per MEDIA.md §5 and §10.3.
pub fn messages_json(req: &LlmRequest) -> anyhow::Result<Value> {
    let mut by_id: std::collections::HashMap<String, &Attachment> =
        std::collections::HashMap::new();
    for attachment in &req.attachments {
        by_id.insert(attachment.id.to_string(), attachment);
    }

    let mut out = Vec::with_capacity(req.messages.len());
    for message in &req.messages {
        if message.parts.is_empty() {
            out.push(json!({ "role": message.role, "content": message.content }));
            continue;
        }
        let mut parts: Vec<Value> = Vec::with_capacity(message.parts.len());
        for part in &message.parts {
            match part {
                ContentPart::Text { text } => parts.push(json!({ "type": "text", "text": text })),
                ContentPart::Attachment { reference } => {
                    let Some(attachment) = by_id.get(reference) else {
                        return Err(MediaError::Invalid(format!(
                            "content part references {reference}, which is not attached to this request"
                        ))
                        .into());
                    };
                    let bytes = attachment.data.as_deref().ok_or_else(|| {
                        MediaError::Invalid(format!(
                            "attachment {} has no bytes loaded",
                            attachment.id
                        ))
                    })?;
                    match attachment.modality.as_str() {
                        "image" => parts.push(json!({
                            "type": "image_url",
                            "image_url": { "url": data_uri(&attachment.mime, bytes) },
                        })),
                        "audio" => {
                            let format = audio_format(&attachment.mime).ok_or_else(|| {
                                MediaError::Unsupported(format!(
                                    "audio mime '{}' cannot be sent as input_audio to provider 'openrouter'",
                                    attachment.mime
                                ))
                            })?;
                            parts.push(json!({
                                "type": "input_audio",
                                "input_audio": {
                                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                                    "format": format,
                                },
                            }));
                        }
                        other => {
                            return Err(MediaError::Unsupported(format!(
                                "{other} input is not accepted by provider 'openrouter'"
                            ))
                            .into());
                        }
                    }
                }
            }
        }
        let mut map = Map::new();
        map.insert("role".into(), json!(message.role));
        map.insert("content".into(), Value::Array(parts));
        out.push(Value::Object(map));
    }
    Ok(Value::Array(out))
}

#[async_trait]
impl Llm for OpenRouter {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
        use futures_util::StreamExt;

        // Built (and validated) before the request exists: an unresolvable attachment
        // ref or a modality this provider cannot take must not cost a network round trip.
        let messages = messages_json(&req)?;
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": true,
            "temperature": req.temperature,
            "max_tokens": req.max_tokens,
            "stream_options": { "include_usage": true },
        });
        if req.json_mode {
            body["response_format"] = json!({ "type": "json_object" });
        }

        let mut resp = self
            .client
            .post(format!("{}/chat/completions", self.cfg.llm.base_url))
            .bearer_auth(&self.cfg.llm.api_key)
            .header("HTTP-Referer", "https://leftspin.dev")
            .header("X-Title", "Leftspin App Harness")
            .json(&body)
            .send()
            .await?;

        // Not every model accepts `response_format`. Rather than fail a run over it,
        // retry once without it and let the prompt carry the JSON instruction.
        if !resp.status().is_success() && req.json_mode && resp.status().as_u16() == 400 {
            let text = resp.text().await.unwrap_or_default();
            if text.contains("response_format") || text.to_lowercase().contains("json") {
                tracing::warn!(model = %req.model, "provider rejected response_format; retrying without it");
                body.as_object_mut().map(|o| o.remove("response_format"));
                resp = self
                    .client
                    .post(format!("{}/chat/completions", self.cfg.llm.base_url))
                    .bearer_auth(&self.cfg.llm.api_key)
                    .header("HTTP-Referer", "https://leftspin.dev")
                    .header("X-Title", "Leftspin App Harness")
                    .json(&body)
                    .send()
                    .await?;
            } else {
                anyhow::bail!("openrouter 400: {text}");
            }
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("openrouter {status}: {text}");
        }

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut text = String::new();
        let mut cache_read: i64 = 0;
        let (mut tokens_in, mut tokens_out) = (0i64, 0i64);

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let frame: String = buf.drain(..pos + 2).collect();
                for line in frame.lines() {
                    let Some(data) = line.strip_prefix("data: ") else {
                        continue;
                    };
                    if data.trim() == "[DONE]" {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(data) else {
                        continue;
                    };
                    if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                        let prompt = usage
                            .get("prompt_tokens")
                            .and_then(|t| t.as_i64())
                            .unwrap_or(tokens_in);
                        let cached = usage
                            .pointer("/prompt_tokens_details/cached_tokens")
                            .and_then(|t| t.as_i64())
                            .unwrap_or(0);
                        // `prompt_tokens` includes the cached ones; the three counts
                        // this runtime bills on are disjoint, so subtract.
                        cache_read = cached.max(0);
                        tokens_in = (prompt - cache_read).max(0);
                        tokens_out = usage
                            .get("completion_tokens")
                            .and_then(|t| t.as_i64())
                            .unwrap_or(tokens_out);
                    }
                    if let Some(delta_text) = v
                        .pointer("/choices/0/delta/content")
                        .and_then(|c| c.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        text.push_str(delta_text);
                        delta(delta_text);
                    }
                }
            }
        }

        let cost = cost_micros(&self.cfg, tokens_in, tokens_out);
        Ok(LlmOutput {
            text,
            tokens_in,
            tokens_out,
            cost_micros: cost,
            model: req.model,
            provider: "openrouter".into(),
            cached: false,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
        })
    }

    fn provider_name(&self) -> &'static str {
        "openrouter"
    }
}

pub fn cost_micros(cfg: &Config, tokens_in: i64, tokens_out: i64) -> i64 {
    (tokens_in * cfg.llm.price_in_micros_per_mtok / 1_000_000)
        + (tokens_out * cfg.llm.price_out_micros_per_mtok / 1_000_000)
}

// ──────────────────────────────── Mock LLM ─────────────────────────────────

/// Deterministic offline provider. Same streaming/journal/cost code path as the
/// live provider, so the whole platform is demoable with zero API keys.
pub struct MockLlm {
    cfg: Config,
    /// The previous request's system prefix, so the mock can simulate a provider
    /// prefix cache instead of always reporting zero.
    last_prefix: std::sync::Mutex<Option<String>>,
}

impl MockLlm {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            last_prefix: std::sync::Mutex::new(None),
        }
    }
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn pick<'a>(seed: u64, options: &[&'a str]) -> &'a str {
    options[(seed as usize) % options.len()]
}

pub fn mock_text(req: &LlmRequest) -> String {
    let last = req
        .messages
        .last()
        .map(|m| m.content.clone())
        .unwrap_or_default();
    let seed = hash(&format!("{}:{}", req.task, last));
    // a caller that asks for JSON gets JSON, whatever the task is
    if req.json_mode && req.task == "chat" {
        return json!({
            "answer": pick(seed, &["read", "write", "summarise", "translate"]),
            "confidence": 0.91,
            "echo": last.chars().take(60).collect::<String>(),
        })
        .to_string();
    }
    match req.task.as_str() {
        "plan" => {
            let concept = pick(
                seed,
                &[
                    "Sunlit citrus still life",
                    "Neon rooftop portrait",
                    "Minimal desert arch",
                    "Analog film coastline",
                ],
            );
            json!({
                "concept": concept,
                "mood": pick(seed, &["warm, editorial", "cool, cinematic", "soft, nostalgic"]),
                "shots": [
                    {"prompt": format!("{concept}, wide establishing shot, 35mm film grain, natural light"), "weight": 0.5},
                    {"prompt": format!("{concept}, close-up detail, shallow depth of field, high contrast"), "weight": 0.3},
                    {"prompt": format!("{concept}, negative space composition, muted palette, editorial"), "weight": 0.2}
                ],
                "negative_prompt": "text, watermark, distorted hands, low contrast",
                "caption": "Made with the studio agent — rendered server-side, approved by you."
            })
            .to_string()
        }
        "review" => {
            let score = 0.72 + ((seed % 25) as f64) / 100.0;
            json!({
                "score": score,
                "notes": pick(seed, &["Composition reads well; subject is centered and lit cleanly.", "Strong color story; the second variant has the best framing.", "Slightly flat lighting, but usable as a hero image."]),
                "verdict": if score > 0.65 { "ship" } else { "retry" }
            })
            .to_string()
        }
        "subscription_audit" => json!({
            "summary": "You're paying for three services you haven't opened in over 60 days.",
            "cancellations": [
                {"name": "CloudNotes Pro", "monthly_usd": 7.99, "last_used_days": 96, "reason": "No sessions logged in 3 months; content already exported."},
                {"name": "FrameBox Storage", "monthly_usd": 4.99, "last_used_days": 71, "reason": "Duplicate of your iCloud plan."}
            ],
            "keep": [
                {"name": "Music Stream", "monthly_usd": 10.99, "reason": "Used weekly."}
            ],
            "monthly_savings_usd": 12.98
        })
        .to_string(),
        _ => {
            // chat
            format!(
                "{} Here's the short version: {} If you want, I can turn this into a step-by-step plan and keep working on it in the background — you can close the app and I'll notify you when it's done.",
                pick(seed, &[
                    "Got it.",
                    "That makes sense.",
                    "Good question.",
                ]),
                pick(seed, &[
                    "the constraint that matters most is how much you can do without the user watching, so the durable path should own the long steps while the device stays responsive.",
                    "I'd split this into a quick first pass (streamed) and a slower enrichment pass that runs server-side and reports back.",
                    "you already have the ingredients; what's missing is a place where the multi-step work survives a restart.",
                ])
            )
        }
    }
}

#[async_trait]
impl Llm for MockLlm {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
        let text = mock_text(&req);
        // stream in small chunks so the client sees real incremental output
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let take = rest
                .char_indices()
                .nth(9)
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            let (chunk, tail) = rest.split_at(take);
            delta(chunk);
            rest = tail;
            tokio::time::sleep(Duration::from_millis(11)).await;
        }
        let tokens_in = req
            .messages
            .iter()
            .map(|m| i64::from(crate::prompt::estimate_tokens(&m.content)))
            .sum::<i64>();
        let tokens_out = i64::from(crate::prompt::estimate_tokens(&text));

        // Simulate the provider's prefix cache the way a real one behaves: the cache
        // key is the *leading* system segment (the app prefix), not the whole message
        // array — every user of an app shares that prefix and its cost. Without this
        // the offline suite cannot assert the one number the caching claim rests on.
        let prefix = req
            .messages
            .first()
            .filter(|m| m.role == "system")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let prefix_read = i64::from(crate::prompt::estimate_tokens(&prefix));
        let prefix_hit = {
            let mut last = self.last_prefix.lock().expect("mock prefix lock");
            let hit = last.as_deref() == Some(prefix.as_str());
            *last = Some(prefix);
            hit
        };
        let cache_read = if prefix_hit { prefix_read } else { 0 };
        let uncached_in = (tokens_in - cache_read).max(0);

        Ok(LlmOutput {
            cost_micros: cost_micros(&self.cfg, uncached_in, tokens_out),
            text,
            tokens_in: uncached_in,
            tokens_out,
            model: req.model,
            provider: "mock".into(),
            cached: false,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
        })
    }

    fn provider_name(&self) -> &'static str {
        "mock"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::Attachment;
    use crate::providers::media::to_app_error;
    use uuid::Uuid;

    fn request(messages: Vec<Msg>, attachments: Vec<Attachment>) -> LlmRequest {
        LlmRequest {
            model: "anthropic/claude-3.5-haiku".into(),
            messages,
            temperature: 0.0,
            max_tokens: 64,
            json_mode: false,
            task: "chat".into(),
            attachments,
        }
    }

    fn attachment(modality: &str, mime: &str, bytes: &[u8]) -> Attachment {
        let mut a = Attachment::new(Uuid::nil(), modality, mime);
        a.bytes = Some(bytes.len() as i64);
        a.data = Some(bytes.to_vec());
        a
    }

    /// The regression that would flush every cached answer and silently re-price every
    /// prompt: adding a field to `Msg` must not change the text-only wire shape.
    #[test]
    fn text_only_messages_serialise_exactly_as_before() {
        let req = request(
            vec![
                Msg::system("You are the app."),
                Msg::user("what is the capital of Portugal"),
                Msg::assistant("Lisbon."),
            ],
            Vec::new(),
        );
        let value = messages_json(&req).unwrap();
        assert_eq!(
            value,
            json!([
                { "role": "system", "content": "You are the app." },
                { "role": "user", "content": "what is the capital of Portugal" },
                { "role": "assistant", "content": "Lisbon." },
            ])
        );
        // and with no parts, the struct itself serialises without a `parts` key at all
        assert_eq!(
            serde_json::to_string(&Msg::user("hi")).unwrap(),
            r#"{"role":"user","content":"hi"}"#
        );
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"content":"You are the app.","role":"system"},{"content":"what is the capital of Portugal","role":"user"},{"content":"Lisbon.","role":"assistant"}]"#
        );
    }

    #[test]
    fn an_image_is_sent_as_an_image_url_data_uri() {
        let image = attachment("image", "image/png", b"PNGBYTES");
        let req = request(
            vec![Msg::user_with_parts(
                "what is wrong with this receipt",
                vec![
                    ContentPart::text("what is wrong with this receipt"),
                    ContentPart::attachment(image.id),
                ],
            )],
            vec![image],
        );
        let content = messages_json(&req).unwrap()[0]["content"].clone();
        assert_eq!(
            content[0],
            json!({ "type": "text", "text": "what is wrong with this receipt" })
        );
        assert_eq!(content[1]["type"], json!("image_url"));
        // b"PNGBYTES" in base64
        assert_eq!(
            content[1]
                .pointer("/image_url/url")
                .and_then(|v| v.as_str()),
            Some("data:image/png;base64,UE5HQllURVM=")
        );
    }

    #[test]
    fn audio_is_sent_as_an_input_audio_part() {
        let audio = attachment("audio", "audio/wav", b"RIFF....WAVE");
        let req = request(
            vec![Msg::user_with_parts(
                "transcribe this",
                vec![ContentPart::attachment(audio.id)],
            )],
            vec![audio],
        );
        let part = messages_json(&req).unwrap()[0]["content"][0].clone();
        assert_eq!(part["type"], json!("input_audio"));
        assert_eq!(part.pointer("/input_audio/format"), Some(&json!("wav")));
        let encoded = part
            .pointer("/input_audio/data")
            .and_then(|v| v.as_str())
            .unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("valid base64");
        assert_eq!(decoded, b"RIFF....WAVE", "the bytes ride verbatim");
    }

    #[test]
    fn a_video_part_fails_closed_before_any_request() {
        let video = attachment("video", "video/mp4", b"ftyp");
        let req = request(
            vec![Msg::user_with_parts(
                "describe",
                vec![ContentPart::attachment(video.id)],
            )],
            vec![video],
        );
        let err = messages_json(&req).unwrap_err();
        let mapped = to_app_error(err);
        assert_eq!(mapped.code(), "media_unsupported");
        assert!(mapped.to_string().contains("video"));
        assert!(mapped.to_string().contains("openrouter"));
    }

    #[test]
    fn a_ref_without_an_attachment_is_media_invalid() {
        let req = request(
            vec![Msg::user_with_parts(
                "look",
                vec![ContentPart::attachment(Uuid::new_v4())],
            )],
            Vec::new(),
        );
        assert_eq!(
            to_app_error(messages_json(&req).unwrap_err()).code(),
            "media_invalid"
        );
    }

    #[test]
    fn content_parts_use_the_spec_field_names() {
        assert_eq!(
            serde_json::to_value(ContentPart::text("hello")).unwrap(),
            json!({ "type": "text", "text": "hello" })
        );
        assert_eq!(
            serde_json::to_value(ContentPart::attachment("att_7f3c1e9a")).unwrap(),
            json!({ "type": "attachment", "ref": "att_7f3c1e9a" })
        );
    }
}
