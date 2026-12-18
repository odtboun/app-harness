use serde_json::{json, Value};

use crate::attachment::Attachment;
use crate::engine::RunCtx;
use crate::providers::llm::Msg;
use crate::providers::media::{to_app_error, VideoRequest};
use crate::workflows::{
    app_config, apply_side_effect, artifact_url, image_request, ledger, media_meta, meter, request,
    store_artifact, system_prompt,
};
use crate::AppError;

const PLAN_PROMPT: &str = "You are an art director for a mobile creative studio. \
Return JSON only: {\"concept\", \"mood\", \"shots\":[{\"prompt\",\"weight\"}], \"negative_prompt\", \"caption\"}.";

const REVIEW_PROMPT: &str = "You are a ruthless creative reviewer. Return JSON only: \
{\"score\": 0..1, \"notes\": string, \"verdict\": \"ship\"|\"retry\"}.";

pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    let prompt = ctx
        .run
        .input
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("a calm editorial poster")
        .to_string();
    // dev-only failure injection (ALLOW_CHAOS) so retry/backoff is testable
    let simulate = ctx
        .run
        .input
        .get("simulate")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let app_cfg = app_config(&ctx.io()).await;
    let model = crate::workflows::route_model(&ctx.cfg, &app_cfg, "studio");

    // `kind` decides which media model is asked: stills (default) or a clip. The shape of
    // the run does not change — plan → generate → review → approval → publish — because a
    // video job is the same job with a different provider call.
    let kind = ctx
        .run
        .input
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("image")
        .to_string();
    if kind != "image" && kind != "video" {
        return Err(AppError::media_invalid(format!(
            "kind '{kind}' is not supported (expected image or video)"
        )));
    }
    // A reference turns the job into img2img / image-to-video / video-to-video. It can be
    // a fresh upload or a previous generation — a media result is feedable input
    // (MEDIA.md §6). A *video* reference only makes sense for `kind: "video"`: Fal's
    // video-to-video endpoints take `{prompt, video_url}`, and there is no still-image
    // equivalent for a clip.
    let reference: Option<Attachment> = match ctx
        .run
        .input
        .get("reference")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
    {
        Some(id) => {
            let resolved = crate::attachment::resolve(
                &ctx.pool,
                &ctx.tenant,
                &ctx.cfg,
                ctx.blobs.as_ref(),
                &[id],
                &["attachment", "image", "video"],
            )
            .await?;
            let reference = resolved
                .into_iter()
                .next()
                .ok_or_else(|| AppError::NotFound(format!("attachment not found: {id}")))?;
            if reference.is_video() && kind != "video" {
                return Err(AppError::media_invalid(format!(
                    "reference {id} is a video; a video reference needs \"kind\": \"video\" \
                     (video-to-video), and kind '{kind}' has no clip equivalent"
                )));
            }
            if !reference.is_image() && !reference.is_video() {
                return Err(AppError::media_invalid(format!(
                    "reference {id} is {}, and a studio reference must be an image or a video",
                    reference.modality
                )));
            }
            Some(reference)
        }
        None => None,
    };
    if !ctx.media.capabilities().image || (kind == "video" && !ctx.media.capabilities().video) {
        return Err(AppError::media_unsupported(format!(
            "{kind} generation is not available on provider '{}'",
            ctx.media.provider_name()
        )));
    }

    ctx.emit(
        "run.progress",
        json!({ "step": "plan", "percent": 5, "media_kind": kind }),
    )
    .await;

    // 1. plan — journaled LLM step
    let plan = ctx
        .step("plan", |io| {
            let prompt = prompt.clone();
            let model = model.clone();
            let system = system_prompt(&app_cfg, PLAN_PROMPT);
            let kind = kind.clone();
            let app_cfg = app_cfg.clone();
            async move {
                let subject = if kind == "video" {
                    "Produce a three-shot plan for a short silent clip."
                } else {
                    "Produce a three-shot plan for a still-image set."
                };
                let messages = vec![
                    Msg::system(system),
                    Msg::user(format!("Brief: {prompt}\n{subject}")),
                ];
                let (preset, api_key) = crate::workflows::resolve_text_key(
                    &io.pool, &io.cfg, &io.tenant, &app_cfg,
                )
                .await?;
                crate::workflows::ensure_llm_key(&io.cfg, io.tenant.app_id, preset, &api_key)?;
                let mut req = request(model, messages, "plan", true);
                req.provider = preset.map(|p| p.name.clone());
                req.api_key = api_key;
                let out = crate::providers::cache::complete(
                    &io,
                    req,
                    std::sync::Arc::new(|_| {}),
                )
                .await
                .map_err(|e| AppError::provider_error(format!("plan: {e}")))?;
                let parsed: Value = serde_json::from_str(&out.text).map_err(|e| {
                    AppError::Unprocessable(format!("planner returned invalid JSON: {e}"))
                })?;
                Ok::<_, AppError>(json!({ "plan": parsed, "cost": out.cost_micros, "tokens_in": out.tokens_in, "tokens_out": out.tokens_out }))
            }
        })
        .await?;

    ctx.invoice(
        plan["cost"].as_i64().unwrap_or(0),
        plan["tokens_in"].as_i64().unwrap_or(0),
        plan["tokens_out"].as_i64().unwrap_or(0),
    );
    let plan_body = plan["plan"].clone();
    ctx.emit("plan.ready", plan_body.clone()).await;

    // 2. generate — durable media step, artifacts land in S3
    let seed = ctx.run.id.as_u128() as u64;
    let primary_prompt = plan_body
        .pointer("/shots/0/prompt")
        .and_then(|v| v.as_str())
        .unwrap_or(&prompt)
        .to_string();
    let negative = plan_body
        .get("negative_prompt")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let media = generate(
        ctx,
        "generate",
        &kind,
        &primary_prompt,
        negative.clone(),
        seed,
        simulate.clone(),
        reference.clone(),
    )
    .await?;

    // 3. review — and one honest retry if the reviewer says it is not good enough
    let review = review_step(ctx, "review", &primary_prompt, &media, &model).await?;
    let mut accepted = media.clone();
    if review["score"].as_f64().unwrap_or(0.0) < 0.62 {
        ctx.emit(
            "run.progress",
            json!({ "step": "retry", "percent": 55, "note": "reviewer asked for a second pass" }),
        )
        .await;
        accepted = generate(
            ctx,
            "generate.retry",
            &kind,
            &primary_prompt,
            negative,
            seed + 104_729,
            simulate.clone(),
            reference,
        )
        .await?;
    }

    // 4. human-in-the-loop gate before the irreversible part
    let approval_payload = json!({
        "title": if kind == "video" { "Publish this clip?" } else { "Publish these renders?" },
        "media_kind": kind,
        "images": accepted,
        "caption": plan_body.get("caption").cloned().unwrap_or(json!("")),
        "summary": format!("{} · {}", plan_body.get("concept").and_then(|v| v.as_str()).unwrap_or("Concept"), plan_body.get("mood").and_then(|v| v.as_str()).unwrap_or("")),
    });
    let decision = ctx
        .await_approval("approve_publish", approval_payload.clone(), 900)
        .await?;

    if decision["decision"].as_str() == Some("rejected") {
        ctx.emit(
            "run.progress",
            json!({ "step": "rejected", "percent": 100 }),
        )
        .await;
        return Ok(json!({
            "published": false,
            "reason": "rejected_by_user",
            "media_kind": kind,
            "images": if kind == "image" { accepted.clone() } else { Vec::<Value>::new() },
            "video": if kind == "video" { accepted.first().cloned().unwrap_or(json!(null)) } else { json!(null) },
            "plan": plan_body,
        }));
    }

    // 5. side effect — idempotent publish (replays return the recorded result)
    let published = ctx
        .step("publish", |io| {
            let images = accepted.clone();
            let caption = plan_body.get("caption").cloned().unwrap_or(json!(""));
            async move {
                let idem = format!("publish:{}", io.run_id);
                let (applied_now, result) = apply_side_effect(
                    &io,
                    "publish",
                    &idem,
                    json!({ "images": images.len(), "caption": caption }),
                )
                .await?;
                ledger(
                    &io,
                    "agent",
                    if applied_now {
                        "side_effect.applied"
                    } else {
                        "side_effect.replayed"
                    },
                    "publish",
                    json!({ "idempotency_key": idem, "images": images.len() }),
                )
                .await?;
                io.emit(
                    "side_effect.applied",
                    json!({ "kind": "publish", "applied_now": applied_now }),
                )
                .await;
                Ok::<_, AppError>(json!({ "applied_now": applied_now, "result": result }))
            }
        })
        .await?;

    ctx.step("notify", |io| {
        let images = accepted.clone();
        async move {
            crate::signals::notify_user(
                &io.cfg,
                &io.pool,
                &io.tenant,
                Some(io.run_id),
                "Your studio job is live",
                "The renders were published. Tap to see them.",
                json!({ "run_id": io.run_id, "type": "published", "images": images }),
            )
            .await;
            Ok::<_, AppError>(true)
        }
    })
    .await?;

    let video = if kind == "video" {
        accepted.first().cloned().unwrap_or(json!(null))
    } else {
        json!(null)
    };
    Ok(json!({
        "published": published["applied_now"].as_bool().unwrap_or(false) || decision["decision"].as_str() == Some("approved"),
        "media_kind": kind,
        // `images` stays the list every existing client reads; a clip is delivered in
        // `video` and the still list is empty rather than lying about a GIF being a still.
        "images": if kind == "image" { accepted.clone() } else { Vec::<Value>::new() },
        "video": video,
        "plan": plan_body,
        "review": review,
        "approval": decision,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn generate(
    ctx: &mut RunCtx,
    step: &str,
    kind: &str,
    prompt: &str,
    negative: Option<String>,
    seed: u64,
    simulate: Option<String>,
    reference: Option<Attachment>,
) -> Result<Vec<Value>, AppError> {
    let prompt = prompt.to_string();
    let kind = kind.to_string();
    let step_label = step.to_string();
    let images = ctx
        .step(&step_label, |io| {
            let prompt = prompt.clone();
            let step_label = step_label.clone();
            let kind = kind.clone();
            let negative = negative.clone();
            let reference = reference.clone();
            async move {
                if io.cfg.allow_chaos {
                    let should_fail = match simulate.as_deref() {
                        Some("fail_once") => io.attempt == 1,
                        Some("fail_always") => true,
                        _ => false,
                    };
                    if should_fail {
                        io.emit(
                            "chaos.injected",
                            json!({ "step": step_label, "attempt": io.attempt }),
                        )
                        .await;
                        return Err(AppError::Unprocessable(format!(
                            "simulated provider failure on attempt {}",
                            io.attempt
                        )));
                    }
                }
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(u8, String)>();
                let pump_io = io.clone();
                let pump = tokio::spawn(async move {
                    while let Some((percent, message)) = rx.recv().await {
                        pump_io
                            .emit(
                                "run.progress",
                                json!({ "step": step_label, "percent": percent, "note": message }),
                            )
                            .await;
                    }
                });
                let progress: crate::providers::media::ProgressSink =
                    std::sync::Arc::new(move |percent, message| {
                        let _ = tx.send((percent, message.to_string()));
                    });
                let prompt_for_meta = prompt.clone();
                // BYOK: the app's own Fal key, decrypted for this step only.
                let media_key = crate::byok::fal_api_key(&io.pool, &io.cfg, &io.tenant).await?;
                crate::workflows::ensure_media_key(&io.cfg, io.tenant.app_id, &media_key)?;
                let media = io.media.with_key(media_key);
                // Which route this generation is on (`text_to_video`, `image_to_video`,
                // `video_to_video`) travels with the artifact's metadata.
                let results: Vec<(crate::providers::media::MediaResult, String)> =
                    if kind == "video" {
                        let request = VideoRequest {
                            prompt: prompt.clone(),
                            duration_sec: 4,
                            aspect: "16:9".into(),
                            reference: reference.clone(),
                        };
                        let mode = request.mode().to_string();
                        let video = media
                            .generate_video(request, progress)
                            .await
                            .map_err(to_app_error)?;
                        vec![(video, mode)]
                    } else {
                        media
                            .generate_image(
                                image_request(prompt, negative, 2, seed, reference.clone()),
                                progress,
                            )
                            .await
                            .map_err(to_app_error)?
                            .into_iter()
                            .map(|image| (image, String::new()))
                            .collect()
                    };
                let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;

                let mut out = Vec::new();
                for (result, mode) in results {
                    let cost = result.cost_micros;
                    let content_type = result.content_type.clone();
                    let width = result.width;
                    let height = result.height;
                    let duration_ms = result.duration_ms;
                    let provider = result.provider.clone();
                    let model = result.model.clone();
                    let mut extra =
                        json!({ "prompt": prompt_for_meta.clone(), "kind": kind.clone() });
                    if !mode.is_empty() {
                        extra["mode"] = json!(mode);
                    }
                    let meta = media_meta(&result, extra);
                    let artifact_kind = if kind == "video" { "video" } else { "image" };
                    let (id, _key) =
                        store_artifact(&io, result.bytes, &content_type, artifact_kind, meta)
                            .await?;
                    let url = artifact_url(&io.cfg, io.tenant.app_id, id);
                    // The unit is the one the provider bills in (MEDIA.md §8), and it comes
                    // from the binding: images by image, clips by second.
                    if kind == "video" {
                        let seconds = duration_ms.unwrap_or(1000) as f64 / 1000.0;
                        meter(&io, "media", seconds, &result.unit, cost).await;
                    } else {
                        meter(&io, "media", 1.0, &result.unit, cost).await;
                    }
                    io.emit(
                        "artifact.created",
                        json!({ "artifact_id": id, "url": url, "content_type": content_type }),
                    )
                    .await;
                    out.push(json!({
                        "artifact_id": id,
                        "url": url,
                        "content_type": content_type,
                        "media_kind": kind,
                        "mode": if mode.is_empty() { Value::Null } else { json!(mode) },
                        "width": width,
                        "height": height,
                        "duration_ms": duration_ms,
                        "provider": provider,
                        "model": model,
                        "cost_micros": cost,
                    }));
                }
                if out.is_empty() {
                    return Err(AppError::Unprocessable(
                        "media provider returned no artifacts".into(),
                    ));
                }
                Ok::<_, AppError>(out)
            }
        })
        .await?;

    let media_cost = images
        .iter()
        .filter_map(|i| i["cost_micros"].as_i64())
        .sum::<i64>();
    ctx.invoice(media_cost, 0, 0);
    Ok(images)
}

async fn review_step(
    ctx: &mut RunCtx,
    step: &str,
    prompt: &str,
    images: &[Value],
    model: &str,
) -> Result<Value, AppError> {
    let prompt = prompt.to_string();
    let images = images.to_vec();
    let model = model.to_string();
    let app_cfg = app_config(&ctx.io()).await;
    let review = ctx
        .step(step, |io| {
            let prompt = prompt.clone();
            let images = images.clone();
            let model = model.clone();
            let app_cfg = app_cfg.clone();
            async move {
                let messages = vec![
                    Msg::system(REVIEW_PROMPT),
                    Msg::user(format!(
                        "Brief: {prompt}\nVariants: {}\nScore the set.",
                        images.len()
                    )),
                ];
                let (preset, api_key) = crate::workflows::resolve_text_key(
                    &io.pool, &io.cfg, &io.tenant, &app_cfg,
                )
                .await?;
                crate::workflows::ensure_llm_key(&io.cfg, io.tenant.app_id, preset, &api_key)?;
                let mut req = request(model, messages, "review", true);
                req.provider = preset.map(|p| p.name.clone());
                req.api_key = api_key;
                let out = crate::providers::cache::complete(
                    &io,
                    req,
                    std::sync::Arc::new(|_| {}),
                )
                .await
                .map_err(|e| AppError::provider_error(format!("review: {e}")))?;
                let parsed: Value = serde_json::from_str(&out.text).unwrap_or_else(|_| {
                    json!({ "score": 0.8, "notes": out.text, "verdict": "ship" })
                });
                Ok::<_, AppError>(json!({ "review": parsed, "cost": out.cost_micros, "tokens_in": out.tokens_in, "tokens_out": out.tokens_out }))
            }
        })
        .await?;
    ctx.invoice(
        review["cost"].as_i64().unwrap_or(0),
        review["tokens_in"].as_i64().unwrap_or(0),
        review["tokens_out"].as_i64().unwrap_or(0),
    );
    Ok(review["review"].clone())
}
