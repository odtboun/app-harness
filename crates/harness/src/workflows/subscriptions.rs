use serde_json::{json, Value};

use crate::engine::RunCtx;
use crate::providers::llm::Msg;
use crate::workflows::{
    app_config, apply_side_effect, ledger, request, route_model, system_prompt,
};
use crate::AppError;

const AUDIT_PROMPT: &str = "You audit a user's recurring subscriptions. Return JSON only: \
{\"summary\", \"cancellations\":[{\"name\",\"monthly_usd\",\"last_used_days\",\"reason\"}], \
 \"keep\":[{\"name\",\"monthly_usd\",\"reason\"}], \"monthly_savings_usd\"}. \
Only propose cancelling things the data clearly supports.";

/// Flagship agent shape: an autonomous run that proposes irreversible actions and
/// waits for a human decision before executing them.
pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    let input = ctx.run.input.clone();
    let app_cfg = app_config(&ctx.io()).await;
    let model = route_model(&ctx.cfg, &app_cfg, "agent");

    let subscriptions = input.get("subscriptions").cloned().unwrap_or_else(|| {
        json!([
            {"name": "Music Stream", "monthly_usd": 10.99, "last_used_days": 2},
            {"name": "CloudNotes Pro", "monthly_usd": 7.99, "last_used_days": 96},
            {"name": "FrameBox Storage", "monthly_usd": 4.99, "last_used_days": 71}
        ])
    });

    let audit = ctx
        .step("analyze", |io| {
            let subscriptions = subscriptions.clone();
            let model = model.clone();
            let system = system_prompt(&app_cfg, AUDIT_PROMPT);
            let app_cfg = app_cfg.clone();
            async move {
                let messages = vec![
                    Msg::system(system),
                    Msg::user(format!("Subscriptions: {subscriptions}")),
                ];
                let (preset, api_key) = crate::workflows::resolve_text_key(
                    &io.pool, &io.cfg, &io.tenant, &app_cfg,
                )
                .await?;
                crate::workflows::ensure_llm_key(&io.cfg, io.tenant.app_id, preset, &api_key)?;
                let mut req = request(model, messages, "subscription_audit", true);
                req.provider = preset.map(|p| p.name.clone());
                req.api_key = api_key;
                let out = crate::providers::cache::complete(
                    &io,
                    req,
                    std::sync::Arc::new(|_| {}),
                )
                .await
                .map_err(|e| AppError::provider_error(format!("audit: {e}")))?;
                let parsed: Value = serde_json::from_str(&out.text)
                    .map_err(|e| AppError::Unprocessable(format!("auditor returned invalid JSON: {e}")))?;
                Ok::<_, AppError>(json!({ "audit": parsed, "cost": out.cost_micros, "tokens_in": out.tokens_in, "tokens_out": out.tokens_out }))
            }
        })
        .await?;

    ctx.invoice(
        audit["cost"].as_i64().unwrap_or(0),
        audit["tokens_in"].as_i64().unwrap_or(0),
        audit["tokens_out"].as_i64().unwrap_or(0),
    );
    let body = audit["audit"].clone();
    ctx.emit("audit.ready", body.clone()).await;

    let cancellations = body
        .get("cancellations")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let decision = ctx
        .await_approval(
            "confirm_cancellations",
            json!({
                "title": "Cancel these subscriptions?",
                "summary": body.get("summary").cloned().unwrap_or(json!("")),
                "cancellations": cancellations,
                "monthly_savings_usd": body.get("monthly_savings_usd").cloned().unwrap_or(json!(0)),
            }),
            900,
        )
        .await?;

    if decision["decision"].as_str() != Some("approved") {
        return Ok(json!({
            "canceled": [],
            "kept": body.get("keep").cloned().unwrap_or(json!([])),
            "savings_monthly_usd": 0,
            "reason": "rejected_by_user",
        }));
    }

    let canceled = ctx
        .step("cancel", |io| {
            let cancellations = cancellations.clone();
            async move {
                let mut applied = Vec::new();
                for item in cancellations.as_array().cloned().unwrap_or_default() {
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("service");
                    let idem = format!("cancel:{}:{}", io.run_id, name);
                    let (applied_now, result) = apply_side_effect(
                        &io,
                        "subscription_cancel",
                        &idem,
                        json!({ "service": name, "monthly_usd": item.get("monthly_usd") }),
                    )
                    .await?;
                    ledger(
                        &io,
                        "agent",
                        if applied_now { "side_effect.applied" } else { "side_effect.replayed" },
                        "subscription",
                        json!({ "service": name, "idempotency_key": idem }),
                    )
                    .await?;
                    io.emit(
                        "side_effect.applied",
                        json!({ "kind": "subscription_cancel", "service": name, "applied_now": applied_now }),
                    )
                    .await;
                    applied.push(json!({
                        "name": name,
                        "applied_now": applied_now,
                        "result": result,
                    }));
                }
                Ok::<_, AppError>(applied)
            }
        })
        .await?;

    let savings = body
        .get("monthly_savings_usd")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let canceled_count = canceled.len();
    ctx.step("notify", move |io| {
        let savings = savings;
        async move {
            crate::signals::notify_user(
                &io.cfg,
                &io.pool,
                &io.tenant,
                Some(io.run_id),
                "Subscriptions canceled",
                &format!(
                    "Your agent canceled {} subscriptions and saved ${:.2}/mo.",
                    canceled_count, savings
                ),
                json!({ "run_id": io.run_id, "type": "agent_completed" }),
            )
            .await;
            Ok::<_, AppError>(true)
        }
    })
    .await?;

    Ok(json!({
        "canceled": canceled,
        "kept": body.get("keep").cloned().unwrap_or(json!([])),
        "savings_monthly_usd": savings,
        "summary": body.get("summary").cloned().unwrap_or(json!("")),
    }))
}
