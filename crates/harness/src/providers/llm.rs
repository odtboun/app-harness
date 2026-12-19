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

/// A secret carried through a request struct: cloneable, and **redacted in `Debug`**, so a
/// `tracing::debug!(?req)` can never print a tenant's provider key.
#[derive(Clone, Default)]
pub struct SecretString(pub String);

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl SecretString {
    pub fn as_str(&self) -> &str {
        &self.0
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
    /// Per-app provider key (`app_secrets`), decrypted per request for the tenant that is
    /// running. `None` means "use the deployment's key from the environment".
    pub api_key: Option<SecretString>,
    /// Provider-shaped messages, forwarded **verbatim** when set. The OpenAI shim uses
    /// this so that assistant turns carrying `tool_calls` and `role: "tool"` turns
    /// carrying `tool_call_id` round-trip byte for byte: modelling every field of
    /// OpenAI's message grammar here would be a parser that drifts from the spec.
    /// `messages` is ignored when this is present.
    pub raw_messages: Option<Vec<Value>>,
    /// OpenAI-shaped tool declarations, passed through **verbatim**. The App Harness
    /// never executes a tool and never validates its arguments: the model proposes,
    /// the caller runs it and sends the result back as a `role: "tool"` message. That
    /// is why none of this needs a credential handle — no secret passes through here.
    pub tools: Vec<Value>,
    /// `"auto"` | `"none"` | `"required"` | `{"type":"function","function":{"name":…}}`
    pub tool_choice: Option<Value>,
    /// A string or an array of up to four strings, as OpenAI accepts it.
    pub stop: Option<Value>,
    pub top_p: Option<f32>,
    /// `{"type":"json_object"}` or `{"type":"json_schema",…}`, again verbatim. Wins
    /// over `json_mode`, which is the older shorthand the shipped workflows use.
    pub response_format: Option<Value>,
    /// OpenAI's end-user identifier — mapped to our external user id, never trusted for
    /// metering on its own (the run's tenant is the authority).
    pub user: Option<String>,
    /// Deployment preset that must answer this request, from the app's
    /// `config.llm.provider` (falling back to the deployment default). `None` means "the
    /// default backend" (mock, or a direct caller that does not route).
    pub provider: Option<String>,
}

impl Default for LlmRequest {
    /// Only for tests and the struct-update shorthand (`..Default::default()`). The
    /// shipped paths build a request through `workflows::request`.
    fn default() -> Self {
        Self {
            model: String::new(),
            messages: Vec::new(),
            temperature: 0.7,
            max_tokens: 1024,
            json_mode: false,
            task: "chat".into(),
            attachments: Vec::new(),
            api_key: None,
            raw_messages: None,
            tools: Vec::new(),
            tool_choice: None,
            stop: None,
            top_p: None,
            response_format: None,
            user: None,
            provider: None,
        }
    }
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
    /// Tools the model asked the caller to run. **Nothing here has been executed.**
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// `"stop"` | `"length"` | `"tool_calls"` | `"content_filter"` — forwarded so a
    /// client can tell a truncated answer from a finished one.
    #[serde(default)]
    pub finish_reason: String,
}

/// One tool call the model proposed, in OpenAI's shape. `arguments` is a JSON *string*,
/// accumulated from stream fragments, not an object: it is the caller's job to parse it,
/// and re-serialising an object here would silently normalise what the model produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    pub fn function(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }
}

/// What a provider call emits while it runs. Text is the common case; a tool-call
/// fragment carries the raw OpenAI delta pieces so a streaming client can print the
/// arguments as they arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmDelta {
    Text(String),
    /// `index` is the position in the final `tool_calls` array; `id` and `name` arrive
    /// on the first fragment only, `arguments` on every one.
    ToolCall {
        index: i64,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
}

impl LlmDelta {
    pub fn text(&self) -> Option<&str> {
        match self {
            LlmDelta::Text(text) => Some(text.as_str()),
            LlmDelta::ToolCall { .. } => None,
        }
    }
}

pub type DeltaSink = Arc<dyn Fn(LlmDelta) + Send + Sync>;

#[async_trait]
pub trait Llm: Send + Sync {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput>;
    /// Preset/provider name for reporting (`openrouter`, `fal`, `mock`).
    fn provider_name(&self) -> &str;
}

// ────────────────────────────── OpenRouter ─────────────────────────────────

pub struct OpenRouter {
    client: reqwest::Client,
    cfg: Config,
    /// Preset name reported by `provider_name()` and on every `LlmOutput`.
    name: String,
    /// Base URL, auth header and scheme come from the deployment preset so any
    /// OpenAI-compatible endpoint fits without a rebuild (`config.llm.provider`).
    base_url: String,
    auth_header: String,
    auth_scheme: String,
    /// Deployment-level fallback key for this provider (empty under strict BYOK).
    api_key: String,
}

impl OpenRouter {
    pub fn new(cfg: Config) -> Self {
        let preset = crate::config::LlmPreset {
            name: if cfg.llm.provider == "mock" {
                "openrouter".into()
            } else {
                cfg.llm.provider.clone()
            },
            base_url: cfg.llm.base_url.clone(),
            auth_header: "Authorization".into(),
            auth_scheme: "Bearer".into(),
            key_secret: "llm_api_key".into(),
            default_model: cfg.llm.default_model.clone(),
            cheap_model: cfg.llm.cheap_model.clone(),
            fallback_model: cfg.llm.fallback_model.clone(),
            api_key: cfg.llm.api_key.clone(),
        };
        Self::from_preset(cfg, &preset)
    }

    /// One concrete OpenAI-compatible backend for a deployment preset.
    pub fn from_preset(cfg: Config, preset: &crate::config::LlmPreset) -> Self {
        let client = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(120))
            .build()
            .expect("http client");
        Self {
            client,
            cfg,
            name: preset.name.clone(),
            base_url: preset.base_url.trim_end_matches('/').to_string(),
            auth_header: preset.auth_header.clone(),
            auth_scheme: preset.auth_scheme.clone(),
            api_key: preset.api_key.clone(),
        }
    }

    /// `Authorization`: `Bearer <key>` (OpenRouter/OpenAI) or `Key <key>` (Fal relay).
    fn auth_value(&self, api_key: Option<&SecretString>) -> String {
        let key = api_key
            .map(|k| k.as_str().to_string())
            .unwrap_or_else(|| self.api_key.clone());
        if self.auth_scheme.trim().is_empty() {
            key
        } else {
            format!("{} {key}", self.auth_scheme.trim())
        }
    }

    fn post(&self, body: &Value, api_key: Option<&SecretString>) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            // a tenant's own key wins; the deployment key is the fallback, not the default
            .header(&self.auth_header, self.auth_value(api_key))
            .json(body);
        if self.name == "openrouter" {
            req = req
                .header("HTTP-Referer", "https://leftspin.dev")
                .header("X-Title", "Leftspin App Harness");
        }
        req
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
    // Passthrough: the caller already speaks the provider's grammar. Validated only for
    // shape (an array), never rewritten — a normalised message is a different request.
    if let Some(raw) = &req.raw_messages {
        return Ok(Value::Array(raw.clone()));
    }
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
        // Passthrough fields. An explicit `response_format` wins over the shorthand.
        if let Some(format) = &req.response_format {
            body["response_format"] = format.clone();
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req.tools);
            if let Some(choice) = &req.tool_choice {
                body["tool_choice"] = choice.clone();
            }
        }
        if let Some(stop) = &req.stop {
            body["stop"] = stop.clone();
        }
        if let Some(top_p) = req.top_p {
            body["top_p"] = json!(top_p);
        }
        if let Some(user) = &req.user {
            body["user"] = json!(user);
        }

        let mut resp = self.post(&body, req.api_key.as_ref()).send().await?;

        // Not every model accepts `response_format`. Rather than fail a run over it,
        // retry once without it and let the prompt carry the JSON instruction.
        if !resp.status().is_success() && req.json_mode && resp.status().as_u16() == 400 {
            let text = resp.text().await.unwrap_or_default();
            if text.contains("response_format") || text.to_lowercase().contains("json") {
                tracing::warn!(model = %req.model, "provider rejected response_format; retrying without it");
                body.as_object_mut().map(|o| o.remove("response_format"));
                resp = self.post(&body, req.api_key.as_ref()).send().await?;
            } else {
                anyhow::bail!("{} 400: {text}", self.name);
            }
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("{} {status}: {text}", self.name);
        }

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut text = String::new();
        let mut cache_read: i64 = 0;
        let (mut tokens_in, mut tokens_out) = (0i64, 0i64);
        // tool calls are assembled by index: the first fragment carries id + name, the
        // rest carry pieces of the arguments string
        let mut calls: std::collections::BTreeMap<i64, ToolCall> = Default::default();
        let mut finish_reason = String::new();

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
                    if let Some(reason) = v
                        .pointer("/choices/0/finish_reason")
                        .and_then(|r| r.as_str())
                    {
                        finish_reason = reason.to_string();
                    }
                    if let Some(fragments) = v
                        .pointer("/choices/0/delta/tool_calls")
                        .and_then(|c| c.as_array())
                    {
                        for fragment in fragments {
                            let index = fragment.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
                            let id = fragment.get("id").and_then(|i| i.as_str());
                            let name = fragment.pointer("/function/name").and_then(|n| n.as_str());
                            let arguments = fragment
                                .pointer("/function/arguments")
                                .and_then(|a| a.as_str())
                                .unwrap_or("");
                            let entry = calls.entry(index).or_insert_with(|| ToolCall {
                                kind: "function".into(),
                                ..Default::default()
                            });
                            if let Some(id) = id {
                                entry.id = id.to_string();
                            }
                            if let Some(name) = name {
                                entry.function.name = name.to_string();
                            }
                            entry.function.arguments.push_str(arguments);
                            delta(LlmDelta::ToolCall {
                                index,
                                id: id.map(str::to_string),
                                name: name.map(str::to_string),
                                arguments: arguments.to_string(),
                            });
                        }
                    }
                    if let Some(delta_text) = v
                        .pointer("/choices/0/delta/content")
                        .and_then(|c| c.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        text.push_str(delta_text);
                        delta(LlmDelta::Text(delta_text.to_string()));
                    }
                }
            }
        }

        let cost = cost_micros(&self.cfg, tokens_in, tokens_out);
        let tool_calls: Vec<ToolCall> = calls.into_values().collect();
        let finish_reason = if finish_reason.is_empty() {
            if tool_calls.is_empty() {
                "stop".to_string()
            } else {
                "tool_calls".to_string()
            }
        } else {
            finish_reason
        };
        Ok(LlmOutput {
            text,
            tokens_in,
            tokens_out,
            cost_micros: cost,
            model: req.model,
            provider: self.name.clone(),
            cached: false,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
            tool_calls,
            finish_reason,
        })
    }

    fn provider_name(&self) -> &str {
        &self.name
    }
}

/// Routes one request to the deployment preset named by `req.provider` (the app's
/// `config.llm.provider`); an absent or unknown preset falls back to the deployment
/// default. Presets are built from deployment config only, so clients never supply URLs.
pub struct LlmRouter {
    default: Arc<dyn Llm>,
    routes: std::collections::HashMap<String, Arc<dyn Llm>>,
    name: String,
}

impl LlmRouter {
    pub fn new(default_name: &str, routes: Vec<(String, Arc<dyn Llm>)>) -> Self {
        let map: std::collections::HashMap<String, Arc<dyn Llm>> = routes.into_iter().collect();
        let default = map
            .get(default_name)
            .cloned()
            .or_else(|| map.values().next().cloned())
            .expect("llm router needs at least one provider");
        Self {
            default,
            routes: map,
            name: default_name.to_string(),
        }
    }
}

#[async_trait]
impl Llm for LlmRouter {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
        let target = req
            .provider
            .as_deref()
            .and_then(|name| self.routes.get(name))
            .cloned()
            .unwrap_or_else(|| self.default.clone());
        target.complete(req, delta).await
    }

    fn provider_name(&self) -> &str {
        &self.name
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

/// The tool the mock proposes: the first declared tool, with an argument derived from
/// the user's last turn so a test can assert the whole round trip without a provider.
/// The text a provider would see as "the prompt": the message contents, in order. The
/// shim sends `raw_messages`, so reading only `messages` would count zero tokens for
/// every shim run and make it look free in the mock.
pub fn prompt_text(req: &LlmRequest) -> String {
    if let Some(raw) = &req.raw_messages {
        return raw
            .iter()
            .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
    }
    req.messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// One tool call per turn by default. When the user's turn contains the test marker
/// `[multi]`, propose the first two declared tools in the same round — the shape
/// the agent workflow must drain before the next model call.
fn mock_tool_calls(req: &LlmRequest) -> Vec<(String, String)> {
    let raw_user = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.clone())
        .or_else(|| {
            req.raw_messages.as_ref().and_then(|raw| {
                raw.iter()
                    .rev()
                    .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
                    .and_then(|m| m.get("content").and_then(|c| c.as_str()))
                    .map(str::to_string)
            })
        })
        .unwrap_or_default();
    if raw_user.contains("[multi]") && req.tools.len() >= 2 {
        let names: Vec<String> = req
            .tools
            .iter()
            .take(2)
            .filter_map(|tool| tool.pointer("/function/name").and_then(|n| n.as_str()))
            .map(str::to_string)
            .collect();
        if names.len() == 2 {
            return vec![
                (
                    names[0].clone(),
                    json!({ "query": "parallel a" }).to_string(),
                ),
                (
                    names[1].clone(),
                    json!({ "query": "parallel b" }).to_string(),
                ),
            ];
        }
    }
    vec![mock_tool_call(req)]
}

fn mock_tool_call(req: &LlmRequest) -> (String, String) {
    let name = req
        .tools
        .first()
        .and_then(|tool| tool.pointer("/function/name"))
        .and_then(|name| name.as_str())
        .unwrap_or("lookup")
        .to_string();
    let query = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(40).collect::<String>())
        .or_else(|| {
            req.raw_messages.as_ref().and_then(|raw| {
                raw.iter()
                    .rev()
                    .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
                    .and_then(|m| m.get("content").and_then(|c| c.as_str()))
                    .map(|c| c.chars().take(40).collect::<String>())
            })
        })
        .unwrap_or_default();
    (name, json!({ "query": query }).to_string())
}

pub fn mock_text(req: &LlmRequest) -> String {
    let last = match req.messages.last() {
        Some(m) if req.raw_messages.is_none() => m.content.clone(),
        _ => prompt_text(req)
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .to_string(),
    };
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
        // A model with tools in front of it asks for one, then — once the caller has sent
        // the result back as `role: "tool"` — answers in text. That two-turn shape is what
        // the OpenAI shim's tests need, and it is what a real model does.
        let already_has_result = req.messages.iter().any(|m| m.role == "tool")
            || req
                .raw_messages
                .as_ref()
                .map(|raw| {
                    raw.iter()
                        .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
                })
                .unwrap_or(false);
        let wants_tool = !req.tools.is_empty()
            && !already_has_result
            && req
                .tool_choice
                .as_ref()
                .and_then(|c| c.as_str())
                .map(|c| c != "none")
                .unwrap_or(true);

        if wants_tool {
            let proposed = mock_tool_calls(&req);
            let mut calls = Vec::with_capacity(proposed.len());
            for (ci, (name, arguments)) in proposed.iter().enumerate() {
                let id = format!("call_mock_{}", ci + 1);
                // stream the arguments in fragments, the way a provider does
                let mut rest = arguments.as_str();
                let mut first = true;
                while !rest.is_empty() {
                    let take = rest
                        .char_indices()
                        .nth(5)
                        .map(|(i, _)| i)
                        .unwrap_or(rest.len());
                    let (chunk, tail) = rest.split_at(take);
                    delta(LlmDelta::ToolCall {
                        index: ci as i64,
                        id: first.then(|| id.clone()),
                        name: first.then(|| name.clone()),
                        arguments: chunk.to_string(),
                    });
                    first = false;
                    rest = tail;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                calls.push(ToolCall::function(id, name.clone(), arguments.clone()));
            }
            let tokens_in = i64::from(crate::prompt::estimate_tokens(&prompt_text(&req)));
            return Ok(LlmOutput {
                cost_micros: cost_micros(&self.cfg, tokens_in, 8),
                text: String::new(),
                tokens_in,
                tokens_out: 8,
                model: req.model,
                provider: "mock".into(),
                cached: false,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                tool_calls: calls,
                finish_reason: "tool_calls".into(),
            });
        }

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
            delta(LlmDelta::Text(chunk.to_string()));
            rest = tail;
            tokio::time::sleep(Duration::from_millis(11)).await;
        }
        let tokens_in = i64::from(crate::prompt::estimate_tokens(&prompt_text(&req)));
        let tokens_out = i64::from(crate::prompt::estimate_tokens(&text));

        // Simulate the provider's prefix cache the way a real one behaves: the cache
        // key is the *leading* system segment (the app prefix), not the whole message
        // array — every user of an app shares that prefix and its cost. Without this
        // the offline suite cannot assert the one number the caching claim rests on.
        let prefix = if let Some(m) = req.messages.first().filter(|m| m.role == "system") {
            m.content.clone()
        } else {
            req.raw_messages
                .as_ref()
                .and_then(|raw| raw.first())
                .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
                .and_then(|m| m.get("content").and_then(|c| c.as_str()))
                .map(str::to_string)
                .unwrap_or_default()
        };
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
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
        })
    }

    fn provider_name(&self) -> &str {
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
            ..Default::default()
        }
    }

    fn attachment(modality: &str, mime: &str, bytes: &[u8]) -> Attachment {
        let mut a = Attachment::new(Uuid::nil(), modality, mime);
        a.bytes = Some(bytes.len() as i64);
        a.data = Some(bytes.to_vec());
        a
    }

    /// The two-turn tool shape the OpenAI shim depends on: asked with tools, the model
    /// proposes one; once a `role: "tool"` result is in the history, it answers in text.
    #[tokio::test]
    async fn a_tool_request_is_proposed_then_answered_after_the_result() {
        let cfg = crate::config::test_config();
        let llm = MockLlm::new(cfg);
        let mut req = request(vec![Msg::user("find the receipt total")], Vec::new());
        req.tools = vec![json!({
            "type": "function",
            "function": { "name": "lookup_receipt", "parameters": { "type": "object" } }
        })];

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_seen = seen.clone();
        let sink: DeltaSink = std::sync::Arc::new(move |d| {
            if let LlmDelta::ToolCall { arguments, .. } = d {
                sink_seen.lock().expect("lock").push(arguments);
            }
        });
        let out = llm.complete(req.clone(), sink).await.expect("complete");
        let fragments = seen.lock().expect("lock").clone();

        assert_eq!(out.finish_reason, "tool_calls");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].function.name, "lookup_receipt");
        assert!(out.text.is_empty());
        // the arguments arrived in pieces and accumulate to the final value
        assert!(fragments.len() > 1, "arguments should stream in fragments");
        assert_eq!(fragments.concat(), out.tool_calls[0].function.arguments);

        // second turn: the caller sends the result back
        req.messages = vec![
            Msg::user("find the receipt total"),
            Msg {
                role: "tool".into(),
                content: "42.00".into(),
                parts: Vec::new(),
            },
        ];
        let out = llm
            .complete(req, std::sync::Arc::new(|_| {}))
            .await
            .expect("complete");
        assert_eq!(out.finish_reason, "stop");
        assert!(out.tool_calls.is_empty());
        assert!(!out.text.is_empty());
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
