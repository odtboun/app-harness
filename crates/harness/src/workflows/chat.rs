use serde_json::{json, Value};

use crate::attachment::{self, Attachment};
use crate::engine::{RunCtx, StepIo};
use crate::providers::llm::{ContentPart, Msg};
use crate::providers::media::{llm_to_app_error, to_app_error, SpeechRequest};
use crate::workflows::{
    app_config, load_memory, media_meta, meter, request, route_model, save_memory, store_artifact,
};
use crate::AppError;

const DEFAULT_PROMPT: &str = "You are the assistant inside a mobile app. Be concise, warm, and concrete. \
You can run long jobs in the background on the platform, so when something takes time, say you will \
keep working and notify the user.";

pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    let message = ctx
        .run
        .input
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if message.trim().is_empty() {
        return Err(AppError::BadRequest("input.message is required".into()));
    }
    let source = ctx
        .run
        .input
        .pointer("/client_context/source")
        .and_then(|v| v.as_str())
        .unwrap_or("organic")
        .to_string();

    let cfg_snapshot = ctx.cfg.clone();
    let app_cfg = app_config(&ctx.io()).await;

    // Attachments were resolved and ownership-checked when the run was created
    // (`api::runs::create`), so this is metadata only — still no bytes in the journal.
    let attachments: Vec<Attachment> = serde_json::from_value(
        ctx.run
            .input
            .get("attachments")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )
    .unwrap_or_default();
    let voice = ctx
        .run
        .input
        .get("voice")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || app_cfg
            .pointer("/reply_audio")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    // Sending raw audio as `input_audio` only makes sense for an audio-capable model;
    // the transcription is what makes audio work everywhere else.
    let native_audio = app_cfg
        .pointer("/media/audio_input")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_frame_extractor = app_cfg
        .pointer("/media/frame_extractor")
        .map(|v| !v.is_null() && v != &json!(false))
        .unwrap_or(false);
    // A clip reaches the model by one of two routes (`MEDIA.md` §5): a journaled
    // `video.describe` call to a media provider that understands video, or frames the app
    // has already extracted. Nothing is transcoded on either side, so a run with neither
    // is rejected — but the message names the model id to configure, because "no text
    // provider accepts video" is not the same claim as "nothing can see a video".
    let has_video_understanding = ctx.media.capabilities().video_understanding;
    if attachments.iter().any(|a| a.is_video()) && !has_video_understanding && !has_frame_extractor
    {
        return Err(AppError::media_unsupported(
            "video input needs video understanding: set media.video_understanding_model \
             (FAL_VIDEO_UNDERSTANDING_MODEL, e.g. fal-ai/video-understanding) on the media provider, \
             or configure media.frame_extractor in the app config and send image frames",
        ));
    }
    if !attachments.is_empty() {
        ctx.emit(
            "media.attachments",
            json!({
                "attachments": attachments.iter().map(|a| a.meta_json()).collect::<Vec<_>>(),
            }),
        )
        .await;
    }

    let memory = ctx
        .step("memory.read", |io| async move {
            let rows = load_memory(&io, 12).await;
            Ok::<_, AppError>(rows)
        })
        .await?;

    let blocked_terms: Vec<String> = app_cfg
        .pointer("/guardrails/blocked_terms")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(|s| s.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let lower = message.to_lowercase();
    if let Some(term) = blocked_terms.iter().find(|t| lower.contains(t.as_str())) {
        ctx.emit(
            "guardrail.blocked",
            json!({ "term": term, "policy": "blocked_terms" }),
        )
        .await;
        return Ok(json!({
            "blocked": true,
            "reason": "guardrail",
            "message": "That request is outside what this app can help with."
        }));
    }

    let model = route_model(&cfg_snapshot, &app_cfg, &source);
    ctx.emit(
        "route.selected",
        json!({ "model": model, "source": source, "workflow": "chat" }),
    )
    .await;

    // ── audio in: a journaled transcription step ────────────────────────────
    // A durable step, not an inline call: a resumed run replays the transcript instead
    // of paying the STT provider twice (MEDIA.md §10.5).
    let audio: Vec<Attachment> = attachments
        .iter()
        .filter(|a| a.is_audio())
        .cloned()
        .collect();
    let transcripts: Vec<Value> = if audio.is_empty() {
        Vec::new()
    } else {
        if !ctx.media.capabilities().transcribe {
            return Err(AppError::media_unsupported(format!(
                "audio input needs transcription and provider '{}' cannot transcribe",
                ctx.media.provider_name()
            )));
        }
        let transcript = ctx
            .step("media.transcribe", |io| {
                let audio = audio.clone();
                async move { transcribe_step(&io, audio).await }
            })
            .await?;
        let cost: i64 = transcript
            .iter()
            .filter_map(|t| t["cost_micros"].as_i64())
            .sum();
        ctx.invoice(cost, 0, 0);
        transcript
    };

    // ── video in: one journaled understanding call per clip ─────────────────
    // MEDIA.md §5 route 2. A durable step, not an inline call: a resumed run replays the
    // description instead of paying the understanding model twice (§10.7).
    let videos: Vec<Attachment> = attachments
        .iter()
        .filter(|a| a.is_video())
        .cloned()
        .collect();
    let video_descriptions: Vec<Value> = if videos.is_empty() || !has_video_understanding {
        Vec::new()
    } else {
        // The question *is* the prompt: a provider asked "what breaks at 3 s?" answers
        // better than one asked for a generic caption.
        let describe_prompt = message.trim().to_string();
        let described = ctx
            .step("video.describe", |io| {
                let videos = videos.clone();
                let prompt = describe_prompt.clone();
                async move { describe_step(&io, videos, prompt).await }
            })
            .await?;
        let cost: i64 = described
            .iter()
            .filter_map(|d| d["cost_micros"].as_i64())
            .sum();
        ctx.invoice(cost, 0, 0);
        described
    };

    // ── prompt packaging ────────────────────────────────────────────────────
    // Exactly one place assembles the prompt (docs/HARNESS_RUNTIME_CONTRACT.md
    // §2.2). The app prefix is identical for every user of this app; the per-user
    // block is the second breakpoint and never touches the prefix. Memory used to
    // be concatenated into the system prompt, which made every user's prefix
    // unique and every cache miss invisible.
    let packed = ctx
        .step("prompt.pack", |io| {
            let app_cfg = app_cfg.clone();
            let memory = memory.clone();
            async move {
                let user_meta: Value = match io.tenant.require_user_id() {
                    Ok(user_id) => sqlx::query_scalar("select meta from users where id = $1")
                        .bind(user_id)
                        .fetch_optional(&io.pool)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| json!({})),
                    Err(_) => json!({}),
                };
                let context = crate::prompt::load_context(&io, DEFAULT_PROMPT, &app_cfg).await;
                let prefix = crate::prompt::app_prefix(&context)
                    .map_err(|e| AppError::Other(anyhow::anyhow!("app context: {e}")))?;
                let block = crate::prompt::user_block(&user_meta, &memory);
                let user_block_hash = crate::prompt::sha256_hex(&block);
                crate::prompt::note_run_prefix(&io, context.version, &prefix, &user_block_hash)
                    .await?;
                Ok::<_, AppError>(crate::prompt::PackedRun {
                    prefix: prefix.bytes,
                    block,
                    prefix_hash: prefix.hash,
                    user_block_hash,
                    prefix_tokens_est: prefix.tokens_est,
                    context_version: context.version,
                    legacy: context.legacy,
                })
            }
        })
        .await?;

    let mut history = Vec::new();
    for (key, value) in memory.iter().take(6).rev() {
        if key.starts_with("turn.") {
            if let Some(text) = value.as_str() {
                history.push(Msg::assistant(text.to_string()));
            }
        }
    }

    // The transcript and the video description are *prepended to the user message*, and
    // the tail block (MEDIA.md §4) carries one line of metadata per attachment — after the
    // request, never in the prefix, so an upload cannot move `app_prefix_hash`.
    let mut preface: Vec<String> = video_descriptions
        .iter()
        .filter_map(|d| {
            let text = d["text"].as_str()?;
            let name = d["name"].as_str().unwrap_or("clip");
            Some(format!("# Video: {name}\n\n{text}"))
        })
        .collect();
    preface.extend(
        transcripts
            .iter()
            .filter_map(|t| t["text"].as_str().map(|s| s.to_string())),
    );
    let user_text = if preface.is_empty() {
        message.clone()
    } else {
        format!("{}\n\n{message}", preface.join("\n\n"))
    };
    let user_text = attachment::tail(&user_text, &attachments);
    let transcript_text = transcripts
        .iter()
        .filter_map(|t| t["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let description_text = video_descriptions
        .iter()
        .filter_map(|d| d["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");

    // Which attachments ride in the provider's native field. Images always; audio only
    // when the app says its model takes audio. Anything else stays a tail reference.
    let native: Vec<Attachment> = attachments
        .iter()
        .filter(|a| a.is_image() || (a.is_audio() && native_audio))
        .cloned()
        .collect();
    let mut native = native;
    attachment::hydrate(&ctx.pool, &ctx.tenant, ctx.blobs.as_ref(), &mut native).await?;
    let user_message = if native.is_empty() {
        Msg::user(user_text.clone())
    } else {
        let mut parts = vec![ContentPart::text(user_text.clone())];
        parts.extend(native.iter().map(|a| ContentPart::attachment(a.id)));
        Msg::user_with_parts(user_text.clone(), parts)
    };

    // Two system messages: the shared app prefix, then the frozen per-user block.
    let mut messages = vec![Msg::system(packed.prefix.clone())];
    if !packed.block.is_empty() {
        messages.push(Msg::system(packed.block.clone()));
    }
    messages.extend(history);
    messages.push(user_message);

    // `config.json_mode` lets the same workflow serve extraction/classification apps:
    // the provider is asked for JSON and the parsed value is returned alongside the text.
    let json_mode = app_cfg
        .pointer("/json_mode")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // BYOK: the app's own provider key for its chosen text preset, decrypted for this
    // run only. Resolved before the step so a missing key is a typed error, not an
    // empty-bearer provider 401.
    let (preset, api_key) =
        crate::workflows::resolve_text_key(&ctx.pool, &ctx.cfg, &ctx.tenant, &app_cfg).await?;
    crate::workflows::ensure_llm_key(&ctx.cfg, ctx.tenant.app_id, preset, &api_key)?;
    let mut req = request(model, messages, "chat", json_mode).with_attachments(native.clone());
    req.provider = preset.map(|p| p.name.clone());
    req.api_key = api_key;
    let output = ctx
        .step("llm.complete", |io| async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let pump_io = io.clone();
            let pump = tokio::spawn(async move {
                while let Some(delta) = rx.recv().await {
                    pump_io.emit("token", json!({ "delta": delta })).await;
                }
            });
            let sink: crate::providers::llm::DeltaSink =
                std::sync::Arc::new(move |delta: crate::providers::llm::LlmDelta| {
                    // chat never sends tools, so a tool fragment cannot arrive here
                    if let Some(text) = delta.text() {
                        let _ = tx.send(text.to_string());
                    }
                });
            let out = crate::providers::cache::complete(&io, req.clone(), sink)
                .await
                .map_err(llm_to_app_error)?;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;
            Ok::<_, AppError>(out)
        })
        .await?;

    ctx.invoice(output.cost_micros, output.tokens_in, output.tokens_out);
    ctx.invoice_cached(output.cache_read_tokens, output.cache_write_tokens);

    // ── audio out: a journaled speech step, into an artifact ────────────────
    let spoken: Option<Value> = if voice {
        if !ctx.media.capabilities().speech {
            return Err(AppError::media_unsupported(format!(
                "voice replies need speech synthesis and provider '{}' cannot synthesise",
                ctx.media.provider_name()
            )));
        }
        let text = output.text.clone();
        let voice_name = app_cfg
            .pointer("/voice")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let spoken = ctx
            .step("media.speak", |io| {
                let text = text.clone();
                let voice_name = voice_name.clone();
                async move { speak_step(&io, text, voice_name).await }
            })
            .await?;
        ctx.invoice(spoken["cost_micros"].as_i64().unwrap_or(0), 0, 0);
        Some(spoken)
    } else {
        None
    };

    ctx.step("memory.write", |io| {
        let message = message.clone();
        let answer = output.text.clone();
        async move {
            let key = format!("turn.{}", io.run_id);
            save_memory(&io, &key, json!(answer)).await?;
            save_memory(&io, "last_user_message", json!(message)).await?;
            crate::workflows::meter(&io, "llm", 1.0, "request", 0).await;
            crate::workflows::ledger(
                &io,
                "runtime",
                "memory.write",
                "memory",
                json!({ "key": key }),
            )
            .await?;
            Ok::<_, AppError>(true)
        }
    })
    .await?;

    let parsed = if json_mode {
        serde_json::from_str::<Value>(&output.text).ok()
    } else {
        None
    };

    let audio_artifact_id = spoken
        .as_ref()
        .and_then(|s| s.get("artifact_id"))
        .cloned()
        .unwrap_or(Value::Null);

    Ok(json!({
        "text": output.text,
        "json": parsed,
        "model": output.model,
        "provider": output.provider,
        "app_prefix_hash": packed.prefix_hash,
        "user_block_hash": packed.user_block_hash,
        "context_version": packed.context_version,
        "attachments": attachments.iter().map(|a| a.id).collect::<Vec<_>>(),
        "transcript": if transcript_text.is_empty() { Value::Null } else { json!(transcript_text) },
        "transcripts": transcripts,
        // Which route produced the clip's text (MEDIA.md §10.8): the media provider's
        // understanding call, or frames the app extracted before the run existed.
        "video_route": if videos.is_empty() {
            Value::Null
        } else if has_video_understanding {
            json!("media_provider")
        } else {
            json!("frame_extractor")
        },
        "video_description": if description_text.is_empty() { Value::Null } else { json!(description_text) },
        "video_descriptions": video_descriptions,
        "voice": voice,
        "audio_artifact_id": audio_artifact_id,
        "audio": spoken,
        "usage": {
            "tokens_in": output.tokens_in,
            "tokens_out": output.tokens_out,
            "cache_read_tokens": output.cache_read_tokens,
            "cache_write_tokens": output.cache_write_tokens,
            "prefix_tokens_est": packed.prefix_tokens_est,
            "cost_micros": output.cost_micros,
            "audio_artifact_id": audio_artifact_id,
        }
    }))
}

/// One understanding call per clip, inside a single durable step. The artifact url is
/// minted here rather than carried in the run input: the input is metadata only
/// (MEDIA.md §10.2), and a signed URL that outlives the run in a journal row would be a
/// capability nobody asked for. It is HMAC-bound to the artifact id and expires, so the
/// media provider can fetch the bytes without a user token — no JWT ever leaves the box.
async fn describe_step(
    io: &StepIo,
    videos: Vec<Attachment>,
    prompt: String,
) -> Result<Vec<Value>, AppError> {
    if !io.media.capabilities().video_understanding {
        return Err(AppError::media_unsupported(format!(
            "provider '{}' cannot understand video",
            io.media.provider_name()
        )));
    }
    // BYOK: the app's own Fal key, decrypted for this step only.
    let media_key = crate::byok::fal_api_key(&io.pool, &io.cfg, &io.tenant).await?;
    crate::workflows::ensure_media_key(&io.cfg, io.tenant.app_id, &media_key)?;
    let media = io.media.with_key(media_key);
    let mut out = Vec::with_capacity(videos.len());
    for attachment in &videos {
        let mut attachment = attachment.clone();
        if attachment.url.is_none() {
            attachment.url = Some(crate::workflows::artifact_url(
                &io.cfg,
                io.tenant.app_id,
                attachment.id,
            ));
        }
        let understanding = media
            .understand_video(&attachment, &prompt, false)
            .await
            .map_err(to_app_error)?;
        // Billed in the unit the provider bills in: seconds of video, per the binding
        // (MEDIA.md §8).
        meter(
            io,
            "understand_video",
            understanding.seconds(),
            &understanding.unit,
            understanding.cost_micros,
        )
        .await;
        io.emit(
            "media.described",
            json!({
                "attachment_id": attachment.id,
                "duration_ms": understanding.duration_ms,
                "characters": understanding.text.chars().count(),
                "provider": understanding.provider,
                "cost_micros": understanding.cost_micros,
            }),
        )
        .await;
        out.push(json!({
            "attachment_id": attachment.id,
            "name": attachment.name.clone().unwrap_or_else(|| "clip".into()),
            "text": understanding.text,
            "duration_ms": understanding.duration_ms,
            "seconds": understanding.seconds(),
            "provider": understanding.provider,
            "model": understanding.model,
            "cost_micros": understanding.cost_micros,
            "route": "media_provider",
        }));
    }
    Ok(out)
}

/// One `transcribe` per audio attachment, inside a single durable step. Bytes are loaded
/// here (never stored) and the transcript is what the journal keeps.
async fn transcribe_step(io: &StepIo, audio: Vec<Attachment>) -> Result<Vec<Value>, AppError> {
    let mut loaded = audio;
    attachment::hydrate(&io.pool, &io.tenant, io.blobs.as_ref(), &mut loaded).await?;
    if !io.media.capabilities().transcribe {
        return Err(AppError::media_unsupported(format!(
            "provider '{}' cannot transcribe audio",
            io.media.provider_name()
        )));
    }
    let media_key = crate::byok::fal_api_key(&io.pool, &io.cfg, &io.tenant).await?;
    crate::workflows::ensure_media_key(&io.cfg, io.tenant.app_id, &media_key)?;
    let media = io.media.with_key(media_key);
    let mut out = Vec::with_capacity(loaded.len());
    for attachment in &loaded {
        let transcription = media.transcribe(attachment).await.map_err(to_app_error)?;
        // Billed in the unit the provider bills in: minutes of audio (MEDIA.md §8).
        meter(
            io,
            "transcribe",
            transcription.duration_ms as f64 / 60_000.0,
            "minute",
            transcription.cost_micros,
        )
        .await;
        io.emit(
            "media.transcribed",
            json!({
                "attachment_id": attachment.id,
                "duration_ms": transcription.duration_ms,
                "characters": transcription.text.chars().count(),
                "provider": transcription.provider,
                "cost_micros": transcription.cost_micros,
            }),
        )
        .await;
        out.push(json!({
            "attachment_id": attachment.id,
            "text": transcription.text,
            "duration_ms": transcription.duration_ms,
            "provider": transcription.provider,
            "model": transcription.model,
            "cost_micros": transcription.cost_micros,
        }));
    }
    Ok(out)
}

/// Synthesise the reply into an artifact. Journaled, so a resumed run replays the
/// artifact id instead of paying the TTS provider again — and the cost lands in
/// `usage_records` with unit `kchar`.
async fn speak_step(io: &StepIo, text: String, voice: Option<String>) -> Result<Value, AppError> {
    let media_key = crate::byok::fal_api_key(&io.pool, &io.cfg, &io.tenant).await?;
    crate::workflows::ensure_media_key(&io.cfg, io.tenant.app_id, &media_key)?;
    let media = io.media.with_key(media_key);
    let result = media
        .speak(SpeechRequest {
            text: text.clone(),
            voice,
        })
        .await
        .map_err(to_app_error)?;
    let characters = text.chars().count() as f64;
    let meta = media_meta(&result, json!({ "characters": characters as i64 }));
    let (id, _key) = store_artifact(io, result.bytes, &result.content_type, "audio", meta).await?;
    let url = crate::workflows::artifact_url(&io.cfg, io.tenant.app_id, id);
    meter(
        io,
        "speak",
        characters / 1000.0,
        "kchar",
        result.cost_micros,
    )
    .await;
    io.emit(
        "media.speech",
        json!({ "artifact_id": id, "url": url, "content_type": result.content_type }),
    )
    .await;
    Ok(json!({
        "artifact_id": id,
        "url": url,
        "content_type": result.content_type,
        "duration_ms": result.duration_ms,
        "provider": result.provider,
        "model": result.model,
        "cost_micros": result.cost_micros,
    }))
}
