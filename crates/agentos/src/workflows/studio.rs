use serde_json::{json, Value};
use uuid::Uuid;

use crate::engine::RunCtx;
use crate::providers::llm::Msg;
use crate::workflows::{
    app_config, apply_side_effect, artifact_url, ledger, media_request, meter, request,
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

    ctx.emit("run.progress", json!({ "step": "plan", "percent": 5 }))
        .await;

    // 1. plan — journaled LLM step
    let plan = ctx
        .step("plan", |io| {
            let prompt = prompt.clone();
            let model = model.clone();
            let system = system_prompt(&app_cfg, PLAN_PROMPT);
            async move {
                let messages = vec![
                    Msg::system(system),
                    Msg::user(format!(
                        "Brief: {prompt}\nProduce a three-shot plan for a still-image set."
                    )),
                ];
                let out = io
                    .llm
                    .complete(
                        request(model, messages, "plan", true),
                        std::sync::Arc::new(|_| {}),
                    )
                    .await
                    .map_err(|e| AppError::Other(anyhow::anyhow!("plan: {e}")))?;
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

    let images = generate(
        ctx,
        "generate",
        &primary_prompt,
        negative.clone(),
        seed,
        simulate.clone(),
    )
    .await?;

    // 3. review — and one honest retry if the reviewer says it is not good enough
    let review = review_step(ctx, "review", &primary_prompt, &images, &model).await?;
    let mut accepted = images.clone();
    if review["score"].as_f64().unwrap_or(0.0) < 0.62 {
        ctx.emit(
            "run.progress",
            json!({ "step": "retry", "percent": 55, "note": "reviewer asked for a second pass" }),
        )
        .await;
        accepted = generate(
            ctx,
            "generate.retry",
            &primary_prompt,
            negative,
            seed + 104_729,
            simulate.clone(),
        )
        .await?;
    }

    // 4. human-in-the-loop gate before the irreversible part
    let approval_payload = json!({
        "title": "Publish these renders?",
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
            "images": accepted,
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

    Ok(json!({
        "published": published["applied_now"].as_bool().unwrap_or(false) || decision["decision"].as_str() == Some("approved"),
        "images": accepted,
        "plan": plan_body,
        "review": review,
        "approval": decision,
    }))
}

async fn generate(
    ctx: &mut RunCtx,
    step: &str,
    prompt: &str,
    negative: Option<String>,
    seed: u64,
    simulate: Option<String>,
) -> Result<Vec<Value>, AppError> {
    let prompt = prompt.to_string();
    let step_label = step.to_string();
    let images = ctx
        .step(&step_label, |io| {
            let prompt = prompt.clone();
            let step_label = step_label.clone();
            let negative = negative.clone();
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
                let generated = io
                    .media
                    .generate(media_request(prompt, negative, 2, seed), progress)
                    .await
                    .map_err(|e| AppError::Other(anyhow::anyhow!("media: {e}")))?;
                let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;

                let mut out = Vec::new();
                for image in generated {
                    let cost = image.cost_micros;
                    let (id, _key) = store_artifact(
                        &io,
                        image.bytes,
                        &image.content_type,
                        "image",
                        json!({ "prompt": prompt_for_meta, "width": image.width, "height": image.height }),
                    )
                    .await?;
                    let url = artifact_url(&io.cfg, io.tenant.app_id, id);
                    meter(&io, "media", 1.0, "image", cost).await;
                    io.emit(
                        "artifact.created",
                        json!({ "artifact_id": id, "url": url, "content_type": image.content_type }),
                    )
                    .await;
                    out.push(json!({
                        "artifact_id": id,
                        "url": url,
                        "width": image.width,
                        "height": image.height,
                        "provider": image.provider,
                        "model": image.model,
                        "cost_micros": cost,
                    }));
                }
                if out.is_empty() {
                    return Err(AppError::Unprocessable("media provider returned no images".into()));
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
    let review = ctx
        .step(step, |io| {
            let prompt = prompt.clone();
            let images = images.clone();
            let model = model.clone();
            async move {
                let messages = vec![
                    Msg::system(REVIEW_PROMPT),
                    Msg::user(format!(
                        "Brief: {prompt}\nVariants: {}\nScore the set.",
                        images.len()
                    )),
                ];
                let out = io
                    .llm
                    .complete(
                        request(model, messages, "review", true),
                        std::sync::Arc::new(|_| {}),
                    )
                    .await
                    .map_err(|e| AppError::Other(anyhow::anyhow!("review: {e}")))?;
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

#[allow(dead_code)]
fn unused(_: Uuid) {}
