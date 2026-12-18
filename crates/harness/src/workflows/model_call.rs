//! `model_call` — one capability, one binding, one journaled step.
//!
//! `POST /v1/models/{capability}` is a **run**, not a request/response shortcut
//! (`MODEL_BINDINGS.md` §5): it is journaled, isolated, leased, replayable and metered
//! like anything else, so a two-minute clip job survives the app closing. The single step
//! is `model.invoke`, and it is the same executor `chat` and `studio_job` use — there is no
//! second code path for "call a model directly", because that is the fork this workspace
//! keeps having to remove.
//!
//! Before that step there is one check: the call is priced (unit × quantity, from the
//! binding) and refused with `budget_exceeded` when the estimate would cross the run's
//! `input.budget.max_cost_usd` ceiling. A generated clip cannot be un-bought, so the
//! between-steps budget check is too late for a spend this size.
//!
//! Three things happen inside that one step, in this order:
//!
//! 1. **Resolve the binding** — the app's `config.models` merged over the deployment's
//!    table by capability (§6), so two apps on one deployment can point `image` at
//!    different vendors.
//! 2. **Mint the input url** — an HMAC-signed, expiring, read-only artifact url (§4).
//!    Never a user JWT (that would hand a session to a third party) and never inline
//!    bytes (there is no transport in v1 that takes them, §8).
//! 3. **Execute, store, meter** — bytes become an artifact carrying provider/model/cost/
//!    unit, text is returned as text, and the cost lands in `usage_records` in the unit
//!    the binding names.
//!
//! A resumed or replayed run returns the journaled result of step 1 and therefore does not
//! call the provider a second time. That is why the step exists at all.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::attachment::Attachment;
use crate::engine::{RunCtx, StepIo};
use crate::providers::binding::{ModelBinding, CAPABILITIES};
use crate::providers::media::{
    estimate_cost_micros, to_app_error, Invocation, Media, ModelOutcome, ProgressSink,
};
use crate::workflows::{app_config, artifact_url, ledger, meter, store_artifact};
use crate::AppError;

/// Which attachment modalities a capability takes, and how many (`MODEL_BINDINGS.md` §3).
/// `None` means the runtime does not execute that capability at all.
///
/// `image` takes as many stills as a run may carry, because an edit model can take a list
/// (`{"image_urls": [..]}`) — the *binding* says whether its field is a list, and a scalar
/// field receives the first. Every other capability is one input, which is what its
/// providers document.
pub fn accepted_modalities(capability: &str) -> Option<(&'static [&'static str], usize)> {
    match capability {
        // Text in, text out, through the LLM. Images may ride along as content parts;
        // the OpenAI shim puts them in `messages` and never in this list.
        "chat" => Some((&["image"], crate::attachment::MAX_ATTACHMENTS_PER_RUN)),
        // A still in, a still out — with a reference it is img2img.
        "image" => Some((&["image"], crate::attachment::MAX_ATTACHMENTS_PER_RUN)),
        // A still or a clip in, a clip out: image-to-video or video-to-video.
        "video" => Some((&["image", "video"], 1)),
        "video_understanding" => Some((&["video"], 1)),
        "stt" => Some((&["audio"], 1)),
        // Speech in: text. The text is the prompt.
        "tts" => Some((&[], 0)),
        _ => None,
    }
}

/// Fail closed on a modality mismatch **before** anything is queued or spent — the same
/// gate whether the call arrives through `POST /v1/models/{capability}` or `POST /v1/runs`
/// with `workflow: "model_call"`. The error is typed (`media_invalid` / `model_unsupported`)
/// so a client can tell "wrong attachment" from "this deployment cannot do that".
pub fn check_request(
    capability: &str,
    prompt: Option<&str>,
    attachments: &[Attachment],
) -> Result<(), AppError> {
    if capability == "chat" {
        for attachment in attachments {
            if attachment.modality != "image" {
                return Err(AppError::media_invalid(format!(
                    "chat takes image attachments only; {} is {}",
                    attachment.id, attachment.modality
                )));
            }
        }
        return Ok(());
    }
    let Some((allowed, max)) = accepted_modalities(capability) else {
        return Err(AppError::model_unsupported(format!(
            "capability '{capability}' is not one the App Harness executes ({CAPABILITIES:?})"
        )));
    };
    if attachments.len() > max {
        return Err(AppError::media_invalid(format!(
            "capability '{capability}' takes at most {max} attachment(s), got {}",
            attachments.len()
        )));
    }
    for attachment in attachments {
        if !allowed.contains(&attachment.modality.as_str()) {
            return Err(AppError::media_invalid(format!(
                "capability '{capability}' does not accept a {} attachment ({} is {})",
                attachment.modality, attachment.id, attachment.mime
            )));
        }
    }
    let blank = prompt.map(str::trim).unwrap_or_default().is_empty();
    // Understanding and transcription are asked *about* the media, so the media is what is
    // required; generation and synthesis need text.
    match capability {
        "video_understanding" if attachments.is_empty() => {
            return Err(AppError::media_invalid(
                "video_understanding needs a video attachment",
            ))
        }
        "stt" if attachments.is_empty() => {
            return Err(AppError::media_invalid("stt needs an audio attachment"))
        }
        "image" | "video" | "tts" if blank => {
            return Err(AppError::BadRequest(format!(
                "capability '{capability}' needs input text"
            )))
        }
        _ => {}
    }
    Ok(())
}

/// The binding this app would use for a capability: its own `config.models` entry first,
/// the deployment default second (§6).
pub fn resolve_binding(
    media: &dyn Media,
    app_cfg: &Value,
    capability: &str,
) -> Result<ModelBinding, AppError> {
    ModelBinding::for_app(media.model_bindings(), app_cfg)
        .into_iter()
        .find(|binding| binding.capability == capability)
        .ok_or_else(|| {
            AppError::model_unsupported(format!(
                "capability '{capability}' is not configured on this deployment; \
                 GET /v1/models lists what is"
            ))
        })
}

pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    let capability = ctx
        .run
        .input
        .get("capability")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("input.capability is required".into()))?;
    let prompt = ctx
        .run
        .input
        .get("input")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let params = ctx
        .run
        .input
        .get("params")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({}));
    // Metadata only: the urls are minted inside the step, so nothing user-scoped is
    // journalled and a replay sees exactly what the original attempt saw.
    let attachments: Vec<Attachment> = serde_json::from_value(
        ctx.run
            .input
            .get("attachments")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )
    .unwrap_or_default();
    check_request(&capability, prompt.as_deref(), &attachments)?;

    let messages_in: Option<Vec<Value>> = ctx
        .run
        .input
        .get("messages")
        .and_then(|v| v.as_array())
        .filter(|list| !list.is_empty())
        .cloned();
    if capability == "chat" && prompt.is_none() && messages_in.is_none() {
        return Err(AppError::BadRequest(
            "chat needs input text or a non-empty messages array".into(),
        ));
    }

    let app_cfg = app_config(&ctx.io()).await;

    if capability == "chat" {
        return run_text(ctx, prompt, &params, messages_in, attachments, app_cfg).await;
    }

    // A media call is priced before it runs — unit × quantity on the declared inputs — and a
    // generated clip cannot be un-bought. The ceiling is therefore checked against that
    // estimate here, before the step submits anything to the vendor, using the same
    // `input.budget.max_cost_usd` the engine enforces between steps.
    let binding = resolve_binding(ctx.media.as_ref(), &app_cfg, &capability)?;
    // BYOK pre-flight for media capabilities: no Fal key anywhere -> typed 422 before a step.
    let media_key = crate::byok::fal_api_key(&ctx.pool, &ctx.cfg, &ctx.tenant).await?;
    crate::workflows::ensure_media_key(&ctx.cfg, ctx.tenant.app_id, &media_key)?;
    if let Some(reason) = binding.unavailable_with_key(&ctx.cfg, media_key.is_some()) {
        return Err(AppError::model_unsupported(format!(
            "capability '{capability}' cannot run: {reason}"
        )));
    }
    let estimate_micros = estimate_cost_micros(
        &binding,
        &invocation_for(prompt.clone(), &params, attachments.clone()),
    );
    ctx.assert_budget_for(estimate_micros)?;

    ctx.emit(
        "model.requested",
        json!({
            "capability": capability,
            "attachments": attachments.iter().map(|a| a.id).collect::<Vec<_>>(),
        }),
    )
    .await;

    let outcome = ctx
        .step("model.invoke", |io| {
            let capability = capability.clone();
            let prompt = prompt.clone();
            let params = params.clone();
            let attachments = attachments.clone();
            let app_cfg = app_cfg.clone();
            async move {
                invoke_step(&io, &capability, prompt, &params, attachments, &app_cfg).await
            }
        })
        .await?;

    ctx.invoice(
        outcome
            .get("cost_micros")
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
        0,
        0,
    );
    Ok(outcome)
}

/// The one place an `Invocation` is built from a run's inputs, so the pre-submit cost
/// estimate and the call itself cannot disagree about what would be sent.
fn invocation_for(
    prompt: Option<String>,
    params: &Value,
    attachments: Vec<Attachment>,
) -> Invocation {
    let mut invocation = Invocation {
        prompt,
        duration_sec: params
            .get("duration_sec")
            .and_then(|v| v.as_u64())
            .map(|secs| secs.clamp(1, 600) as u32),
        aspect: params
            .get("aspect")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        detailed: params.get("detailed").and_then(|v| v.as_bool()),
        voice: params
            .get("voice")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        ..Default::default()
    };
    for attachment in attachments {
        // The single slots are the first of their modality; `attachments` keeps every one,
        // in order, for an array-shaped field.
        let slot = match attachment.modality.as_str() {
            "video" => &mut invocation.video,
            "audio" => &mut invocation.audio,
            _ => &mut invocation.image,
        };
        if slot.is_none() {
            *slot = Some(attachment.clone());
        }
        invocation.attachments.push(attachment);
    }
    invocation
}

const DEFAULT_PROMPT: &str = "You are a helpful assistant.";

/// Emit whatever text is buffered as one `token` event. A free function rather than a
/// closure: the closure form borrows its argument across an `await`.
async fn flush_tokens(io: &StepIo, buffer: &mut String) {
    if !buffer.is_empty() {
        let delta = std::mem::take(buffer);
        io.emit("token", json!({ "delta": delta })).await;
    }
}

fn param_f32(params: &Value, key: &str) -> Option<f32> {
    params.get(key).and_then(|v| v.as_f64()).map(|v| v as f32)
}

fn param_u32(params: &Value, key: &str) -> Option<u32> {
    params
        .get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v.min(u32::MAX as u64) as u32)
}

/// The text capability — the OpenAI shim's engine, and `POST /v1/models/chat`.
///
/// Two steps, the same two `chat` uses, so a text call through the shim is a normal run:
/// `prompt.pack` resolves the app's **active** context and records which version produced
/// the prompt (`runs.context_version`, `app_prefix_hash`), then `llm.complete` calls the
/// provider with the caller's messages appended verbatim after that prefix.
///
/// Deliberate choices:
/// - the app prefix is always first, so an app's system prompt applies to a shim request
///   the same way it applies to `chat`, and the prefix cache still hits;
/// - the caller's messages are forwarded as they arrived (`raw_messages`), because an
///   assistant turn carrying `tool_calls` and a `role: "tool"` turn carrying
///   `tool_call_id` are part of the request's meaning;
/// - streamed text is **batched at ~50 ms** into `token` events. One journal row per
///   token would make `run_events` the largest table in the database for a chat app
///   and would add nothing a client can use;
/// - a tool call is emitted as it arrives, never executed and never validated.
async fn run_text(
    ctx: &mut RunCtx,
    prompt: Option<String>,
    params: &Value,
    messages_in: Option<Vec<Value>>,
    attachments: Vec<Attachment>,
    app_cfg: Value,
) -> Result<Value, AppError> {
    let packed = ctx
        .step("prompt.pack", |io| {
            let app_cfg = app_cfg.clone();
            async move {
                let context = crate::prompt::load_context(&io, DEFAULT_PROMPT, &app_cfg).await;
                let prefix = crate::prompt::app_prefix(&context)
                    .map_err(|e| AppError::Other(anyhow::anyhow!("app context: {e}")))?;
                // no per-user block on the shim path: the caller owns its own history
                let block_hash = crate::prompt::sha256_hex("");
                crate::prompt::note_run_prefix(&io, context.version, &prefix, &block_hash).await?;
                Ok::<_, AppError>(crate::prompt::PackedRun {
                    prefix: prefix.bytes,
                    block: String::new(),
                    prefix_hash: prefix.hash,
                    user_block_hash: block_hash,
                    prefix_tokens_est: prefix.tokens_est,
                    context_version: context.version,
                    legacy: context.legacy,
                })
            }
        })
        .await?;

    let mut raw = vec![json!({ "role": "system", "content": packed.prefix })];
    match messages_in {
        Some(list) => raw.extend(list),
        None => {
            if let Some(text) = &prompt {
                raw.push(json!({ "role": "user", "content": text }));
            }
        }
    }

    // BYOK: the tenant's own key for the app's chosen text preset, decrypted for this
    // request only. Absent means "use that provider's deployment key" — never another
    // tenant's.
    let (preset, api_key) =
        crate::workflows::resolve_text_key(&ctx.pool, &ctx.cfg, &ctx.tenant, &app_cfg).await?;
    crate::workflows::ensure_llm_key(&ctx.cfg, ctx.tenant.app_id, preset, &api_key)?;
    let model = params
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            preset
                .map(|p| p.default_model.clone())
                .unwrap_or_else(|| ctx.cfg.llm.default_model.clone())
        });

    let req = crate::providers::llm::LlmRequest {
        model: model.clone(),
        provider: preset.map(|p| p.name.clone()),
        api_key,
        messages: Vec::new(),
        raw_messages: Some(raw),
        temperature: param_f32(params, "temperature").unwrap_or(0.7),
        // OpenAI's newer name for the same thing; both accepted, the new one wins
        max_tokens: param_u32(params, "max_completion_tokens")
            .or_else(|| param_u32(params, "max_tokens"))
            .unwrap_or(1024),
        json_mode: params
            .get("json_mode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        task: "chat".into(),
        attachments,
        tools: params
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        tool_choice: params.get("tool_choice").cloned().filter(|v| !v.is_null()),
        stop: params.get("stop").cloned().filter(|v| !v.is_null()),
        top_p: param_f32(params, "top_p"),
        response_format: params
            .get("response_format")
            .cloned()
            .filter(|v| !v.is_null()),
        user: params
            .get("user")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };

    ctx.emit(
        "model.requested",
        json!({
            "capability": "chat",
            "model": model,
            "context_version": packed.context_version,
            "tools": req.tools.len(),
        }),
    )
    .await;

    let output = ctx
        .step("llm.complete", |io| {
            let req = req.clone();
            async move {
                use std::time::{Duration, Instant};

                let (tx, mut rx) =
                    tokio::sync::mpsc::unbounded_channel::<crate::providers::llm::LlmDelta>();
                let pump_io = io.clone();
                // ~50 ms of text per event, or 160 characters, whichever comes first:
                // a streaming client sees the answer arrive without one journal row
                // per token.
                let pump = tokio::spawn(async move {
                    let mut buffered = String::new();
                    let mut last_flush = Instant::now();
                    loop {
                        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                            Ok(Some(crate::providers::llm::LlmDelta::Text(text))) => {
                                buffered.push_str(&text);
                                if buffered.len() >= 160
                                    || last_flush.elapsed() >= Duration::from_millis(50)
                                {
                                    flush_tokens(&pump_io, &mut buffered).await;
                                    last_flush = Instant::now();
                                }
                            }
                            Ok(Some(crate::providers::llm::LlmDelta::ToolCall {
                                index,
                                id,
                                name,
                                arguments,
                            })) => {
                                flush_tokens(&pump_io, &mut buffered).await;
                                pump_io
                                    .emit(
                                        "tool_call",
                                        json!({
                                            "index": index,
                                            "id": id,
                                            "name": name,
                                            "arguments": arguments,
                                        }),
                                    )
                                    .await;
                            }
                            Ok(None) => {
                                flush_tokens(&pump_io, &mut buffered).await;
                                break;
                            }
                            Err(_) => {
                                if !buffered.is_empty() {
                                    flush_tokens(&pump_io, &mut buffered).await;
                                    last_flush = Instant::now();
                                }
                            }
                        }
                    }
                });
                let sink: crate::providers::llm::DeltaSink = std::sync::Arc::new(move |delta| {
                    let _ = tx.send(delta);
                });
                let out = crate::providers::cache::complete(&io, req, sink)
                    .await
                    .map_err(crate::providers::media::llm_to_app_error)?;
                let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;
                Ok::<_, AppError>(out)
            }
        })
        .await?;

    ctx.invoice(output.cost_micros, output.tokens_in, output.tokens_out);
    ctx.invoice_cached(output.cache_read_tokens, output.cache_write_tokens);

    meter(&ctx.io(), "llm", 1.0, "request", 0).await;
    ledger(
        &ctx.io(),
        "agent",
        "model.invoked",
        "model",
        json!({
            "capability": "chat",
            "model": output.model,
            "provider": output.provider,
            "cost_micros": output.cost_micros,
            "context_version": packed.context_version,
        }),
    )
    .await?;
    ctx.emit(
        "model.invoked",
        json!({
            "capability": "chat",
            "model": output.model,
            "provider": output.provider,
            "cost_micros": output.cost_micros,
            "finish_reason": output.finish_reason,
            "context_version": packed.context_version,
        }),
    )
    .await;

    Ok(json!({
        "text": output.text,
        "tool_calls": output.tool_calls,
        "finish_reason": output.finish_reason,
        "model": output.model,
        "provider": output.provider,
        "tokens_in": output.tokens_in,
        "tokens_out": output.tokens_out,
        "cache_read_tokens": output.cache_read_tokens,
        "cost_micros": output.cost_micros,
        "cached": output.cached,
        "context_version": packed.context_version,
        "app_prefix_hash": packed.prefix_hash,
        "prefix_tokens_est": packed.prefix_tokens_est,
    }))
}

/// One journaled call. Everything a binding says it can do, done once: resolve, mint a
/// signed url, execute, store the bytes, meter in the binding's unit.
async fn invoke_step(
    io: &StepIo,
    capability: &str,
    prompt: Option<String>,
    params: &Value,
    attachments: Vec<Attachment>,
    app_cfg: &Value,
) -> Result<Value, AppError> {
    let binding = resolve_binding(io.media.as_ref(), app_cfg, capability)?;
    let media_key = crate::byok::fal_api_key(&io.pool, &io.cfg, &io.tenant).await?;
    crate::workflows::ensure_media_key(&io.cfg, io.tenant.app_id, &media_key)?;
    // A binding whose key vanished at runtime fails here with a typed error instead of a
    // provider 401 — and `GET /v1/models` says the same thing as `available: false`.
    if let Some(reason) = binding.unavailable_with_key(&io.cfg, media_key.is_some()) {
        return Err(AppError::model_unsupported(format!(
            "capability '{capability}' cannot run: {reason}"
        )));
    }
    let media = io.media.with_key(media_key);

    let invocation = {
        let mut attachments = attachments;
        // §4: the vendor gets a signed, expiring, read-only url — never a user JWT, which
        // would leak a session to a third party. Minted here, at execution time, because the
        // journal carries ids and metadata only and a url expires between attempts.
        crate::attachment::vendor_urls(
            &io.pool,
            &io.tenant,
            &io.cfg,
            io.blobs.as_ref(),
            &mut attachments,
        )
        .await?;
        for attachment in &mut attachments {
            attachment.data = None;
        }
        invocation_for(prompt.clone(), params, attachments)
    };

    // Provider progress → run events, so a queue poll on a long clip is visible in the
    // stream rather than a silent minute.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(u8, String)>();
    let pump_io = io.clone();
    let pump = tokio::spawn(async move {
        while let Some((percent, message)) = rx.recv().await {
            pump_io
                .emit(
                    "run.progress",
                    json!({ "step": "model.invoke", "percent": percent, "note": message }),
                )
                .await;
        }
    });
    let progress: ProgressSink = Arc::new(move |percent, message| {
        let _ = tx.send((percent, message.to_string()));
    });

    let result = media.invoke(&binding, invocation, progress).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;
    let outcome = result.map_err(to_app_error)?;

    let ModelOutcome {
        text,
        bytes,
        content_type,
        modality,
        provider,
        model,
        unit,
        quantity,
        cost_micros,
        width,
        height,
        duration_ms,
    } = outcome;

    // Bytes out become an artifact with its provenance on it (§5, MEDIA.md §10.4).
    let (artifact_id, url) = match bytes {
        Some(bytes) => {
            let content_type = content_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let meta = json!({
                "capability": capability,
                "modality": modality,
                "provider": provider,
                "model": model,
                "unit": unit,
                "quantity": quantity,
                "cost_micros": cost_micros,
                "width": width,
                "height": height,
                "duration_ms": duration_ms,
                "prompt": prompt,
            });
            let kind = match modality.as_str() {
                "image" | "video" | "audio" => modality.clone(),
                _ => "file".to_string(),
            };
            let (id, _key) = store_artifact(io, bytes, &content_type, &kind, meta).await?;
            let url = artifact_url(&io.cfg, io.tenant.app_id, id);
            io.emit(
                "artifact.created",
                json!({ "artifact_id": id, "url": url, "content_type": content_type }),
            )
            .await;
            (Some(id), Some(url))
        }
        None => (None, None),
    };

    // Metered in the unit the binding bills in — `second` for understanding, `kchar` for
    // speech, `minute` for transcription — not in tokens (§5, MEDIA.md §8).
    meter(io, "model_call", quantity, &unit, cost_micros).await;
    ledger(
        io,
        "agent",
        "model.invoked",
        "model",
        json!({
            "capability": capability,
            "provider": provider,
            "model": model,
            "unit": unit,
            "quantity": quantity,
            "cost_micros": cost_micros,
        }),
    )
    .await?;
    io.emit(
        "model.invoked",
        json!({
            "capability": capability,
            "provider": provider,
            "model": model,
            "unit": unit,
            "quantity": quantity,
            "cost_micros": cost_micros,
            "artifact_id": artifact_id,
        }),
    )
    .await;

    Ok(json!({
        "text": text,
        "artifact_id": artifact_id,
        "url": url,
        "content_type": content_type,
        "modality": modality,
        "provider": provider,
        "model": model,
        "unit": unit,
        "quantity": quantity,
        "cost_micros": cost_micros,
        "width": width,
        "height": height,
        "duration_ms": duration_ms,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn attachment(modality: &str, mime: &str) -> Attachment {
        Attachment::new(Uuid::new_v4(), modality, mime)
    }

    #[test]
    fn a_capability_accepts_only_its_own_modality() {
        let video = attachment("video", "video/mp4");
        let audio = attachment("audio", "audio/wav");
        let image = attachment("image", "image/png");

        check_request(
            "video_understanding",
            Some("what happens?"),
            std::slice::from_ref(&video),
        )
        .unwrap();
        check_request("stt", None, std::slice::from_ref(&audio)).unwrap();
        check_request("image", Some("a harbour at dawn"), &[]).unwrap();
        check_request("image", Some("restyle this"), std::slice::from_ref(&image)).unwrap();
        check_request("tts", Some("hello"), &[]).unwrap();

        // …and nothing else: a clip to `stt` is media_invalid before the run exists.
        let err = check_request("stt", None, &[video]).unwrap_err();
        assert_eq!(err.code(), "media_invalid");
        let err = check_request("video_understanding", None, &[audio]).unwrap_err();
        assert_eq!(err.code(), "media_invalid");
        let err = check_request("tts", Some("hello"), &[image]).unwrap_err();
        assert_eq!(err.code(), "media_invalid");
    }

    #[test]
    fn chat_takes_text_and_images_but_not_audio_or_video() {
        let image = attachment("image", "image/png");
        let audio = attachment("audio", "audio/wav");
        check_request("chat", Some("hello"), &[]).unwrap();
        check_request("chat", Some("what is this"), std::slice::from_ref(&image)).unwrap();
        let err = check_request("chat", Some("hello"), std::slice::from_ref(&audio)).unwrap_err();
        assert_eq!(err.code(), "media_invalid");
        // …and it is a capability the harness knows: `GET /v1/models` can list it
        assert!(accepted_modalities("chat").is_some());
    }

    #[test]
    fn an_unknown_capability_is_model_unsupported_not_a_missing_attachment() {
        let err = check_request("hologram", Some("x"), &[]).unwrap_err();
        assert_eq!(err.code(), "model_unsupported");
        assert!(err.to_string().contains("video_understanding"));
    }

    #[test]
    fn generation_needs_text_and_understanding_needs_media() {
        assert_eq!(
            check_request("image", None, &[]).unwrap_err().code(),
            "invalid_request"
        );
        assert_eq!(
            check_request("video_understanding", Some("describe"), &[])
                .unwrap_err()
                .code(),
            "media_invalid"
        );
    }

    #[test]
    fn the_binding_comes_from_the_app_first_then_the_deployment() {
        let mut cfg = crate::config::test_config();
        cfg.media.video_understanding_model = "fal-ai/video-understanding".into();
        let app = json!({ "models": [{
            "capability": "video_understanding",
            "model": "fal-ai/marlin",
            "fields": { "prompt": "prompt", "video_url": "video_url" },
            "result_paths": ["text"],
            "unit": "second",
            "price_micros_per_unit": 500
        }] });

        let resolved = resolve_binding(
            &crate::providers::media::MockMedia::new(cfg),
            &app,
            "video_understanding",
        )
        .unwrap();
        assert_eq!(resolved.model, "fal-ai/marlin");
        assert_eq!(resolved.price_micros, 500);

        // a capability the table does not carry resolves to nothing at all
        let err = resolve_binding(
            &crate::providers::media::MockMedia::new(crate::config::test_config()),
            &json!({}),
            "hologram",
        )
        .unwrap_err();
        assert_eq!(err.code(), "model_unsupported");
        assert!(err.to_string().contains("GET /v1/models"));
    }

    // ── the estimate, and the ceiling it is checked against ────────────────

    fn priced_binding(unit: &str, price_micros: i64) -> ModelBinding {
        ModelBinding {
            capability: "image".into(),
            provider: "fal".into(),
            model: "fal-ai/flux-pro/kontext/multi".into(),
            endpoint: None,
            transport: crate::providers::binding::TRANSPORT_SYNC.into(),
            auth: None,
            auth_header: String::new(),
            auth_env: None,
            auth_scheme: String::new(),
            fields: crate::providers::binding::FieldMap::default(),
            result_paths: vec!["images.0.url".into()],
            unit: unit.into(),
            price_micros,
        }
    }

    #[test]
    fn a_job_is_estimated_as_one_unit_whatever_its_length() {
        let binding = priced_binding("job", 240_000);
        let invocation = invocation_for(
            Some("a clip".into()),
            &json!({ "duration_sec": 8 }),
            Vec::new(),
        );
        assert_eq!(
            crate::providers::media::estimate_cost_micros(&binding, &invocation),
            240_000
        );
        // …whereas a per-second binding multiplies by what was asked for
        let per_second = priced_binding("second", 40_000);
        assert_eq!(
            crate::providers::media::estimate_cost_micros(&per_second, &invocation),
            320_000
        );
    }

    #[test]
    fn an_estimate_over_the_ceiling_is_refused_before_the_vendor_is_called() {
        let estimate = 240_000;
        // $0.20 ceiling: refused, and the message carries both numbers
        let refusal = crate::engine::budget_refusal(Some(200_000), 0, estimate).expect("refused");
        assert!(refusal.starts_with("budget_exceeded:"), "{refusal}");
        assert!(refusal.contains("240000"), "{refusal}");
        assert!(refusal.contains("200000"), "{refusal}");
        // the refusal is the error shape a client already handles from the chat path
        assert_eq!(AppError::QuotaExceeded(refusal).code(), "quota_exceeded");

        // exactly at the ceiling is allowed — unit × quantity is exact, not an approximation
        assert!(crate::engine::budget_refusal(Some(240_000), 0, estimate).is_none());
        // a zero ceiling spends zero
        assert!(crate::engine::budget_refusal(Some(0), 0, estimate).is_some());
        // no ceiling is not a ceiling of zero
        assert!(crate::engine::budget_refusal(None, 0, estimate).is_none());
        // a run that already spent most of its ceiling is refused on the remainder
        assert!(crate::engine::budget_refusal(Some(300_000), 100_000, estimate).is_some());
    }

    #[test]
    fn the_estimate_and_the_call_are_built_from_the_same_invocation() {
        // One builder for both, so "what the budget was checked against" and "what was sent"
        // cannot drift — the failure mode this check exists to prevent.
        let attachment = attachment("image", "image/png");
        let attachment_id = attachment.id;
        let invocation = invocation_for(
            Some("combine".into()),
            &json!({ "duration_sec": 99, "aspect": "9:16", "detailed": true }),
            vec![attachment.clone(), attachment],
        );
        // clamped exactly the way the call clamps it
        assert_eq!(invocation.duration_sec, Some(99));
        assert_eq!(invocation.aspect.as_deref(), Some("9:16"));
        assert_eq!(invocation.detailed, Some(true));
        // every attachment reaches the binding, in order, and the first of the modality is
        // also in its single slot
        assert_eq!(invocation.attachments.len(), 2);
        assert_eq!(invocation.media().len(), 2);
        assert_eq!(invocation.image.as_ref().map(|a| a.id), Some(attachment_id));
    }
}
