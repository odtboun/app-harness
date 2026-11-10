use serde_json::{json, Value};

use crate::engine::RunCtx;
use crate::providers::llm::Msg;
use crate::workflows::{app_config, load_memory, request, route_model, save_memory, system_prompt};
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

    let memory_context = memory
        .iter()
        .map(|(k, v)| format!("- {k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let system = format!(
        "{}\n\nWhat you remember about this user:\n{}",
        system_prompt(&app_cfg, DEFAULT_PROMPT),
        if memory_context.is_empty() {
            "(nothing yet)".to_string()
        } else {
            memory_context
        }
    );

    let mut history = Vec::new();
    for (key, value) in memory.iter().take(6).rev() {
        if key.starts_with("turn.") {
            if let Some(text) = value.as_str() {
                history.push(Msg::assistant(text.to_string()));
            }
        }
    }

    let mut messages = vec![Msg::system(system)];
    messages.extend(history);
    messages.push(Msg::user(message.clone()));

    // `config.json_mode` lets the same workflow serve extraction/classification apps:
    // the provider is asked for JSON and the parsed value is returned alongside the text.
    let json_mode = app_cfg
        .pointer("/json_mode")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let req = request(model, messages, "chat", json_mode);
    let output = ctx
        .step("llm.complete", |io| async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let pump_io = io.clone();
            let pump = tokio::spawn(async move {
                while let Some(delta) = rx.recv().await {
                    pump_io.emit("token", json!({ "delta": delta })).await;
                }
            });
            let sink: crate::providers::llm::DeltaSink = std::sync::Arc::new(move |delta: &str| {
                let _ = tx.send(delta.to_string());
            });
            let out = crate::providers::cache::complete(&io, req.clone(), sink)
                .await
                .map_err(|e| AppError::Other(anyhow::anyhow!("llm: {e}")))?;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), pump).await;
            Ok::<_, AppError>(out)
        })
        .await?;

    ctx.invoice(output.cost_micros, output.tokens_in, output.tokens_out);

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

    Ok(json!({
        "text": output.text,
        "json": parsed,
        "model": output.model,
        "provider": output.provider,
        "usage": {
            "tokens_in": output.tokens_in,
            "tokens_out": output.tokens_out,
            "cost_micros": output.cost_micros,
        }
    }))
}
