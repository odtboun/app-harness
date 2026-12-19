//! Hosted agent workflow: a bounded, journaled model ↔ tool loop.
//!
//! Tools are declared in the app context (`prompt::ToolDecl`) and executed by:
//! - `http`: an app-owned endpoint, HMAC-signed, SSRF-checked, intent-before-effect;
//! - `client`: the run suspends and the app submits a result through
//!   `POST /v1/runs/{id}/tools/{call_id}/result`.
//!
//! Every model round is a journaled step (`llm.round.N`); every tool call has a
//! `tool_calls` row keyed by a deterministic idempotency key derived from
//! (run, round/index, tool, canonical args), matching the SDK reference.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::engine::{suspend_now, RunCtx, StepIo};
use crate::prompt::ToolDecl;
use crate::providers::llm::{LlmOutput, LlmRequest};
use crate::tools;
use crate::workflows::{app_config, load_memory, meter, route_model, save_memory};
use crate::AppError;

const DEFAULT_PROMPT: &str = "You are the agent inside a mobile app. Be concise and concrete. \
Use the available tools when they help; never invent a tool result. When a tool fails, explain \
or try a different approach. You can run long jobs in the background on the platform, so when \
something takes time, say you will keep working and notify the user.";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentPack {
    prefix: String,
    block: String,
    prefix_hash: String,
    user_block_hash: String,
    prefix_tokens_est: i32,
    context_version: i32,
    legacy: bool,
    tools: Vec<ToolDecl>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct ToolRow {
    status: String,
    result: Option<Value>,
    error: Option<String>,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    attempts: i32,
}

pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    let message = ctx
        .run
        .input
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if message.is_empty() {
        return Err(AppError::BadRequest("input.message is required".into()));
    }
    let source = ctx
        .run
        .input
        .pointer("/client_context/source")
        .and_then(|v| v.as_str())
        .unwrap_or("organic")
        .to_string();
    let app_cfg = app_config(&ctx.io()).await;
    let production = ctx.cfg.env_name == "production" || ctx.cfg.env_name == "prod";

    let memory = ctx
        .step("memory.read", |io| async move {
            let rows = load_memory(&io, 12).await;
            Ok::<_, AppError>(rows)
        })
        .await?;

    // Prompt + declarations travel together in the journal: a replay must see the
    // exact tool declarations (including executor fields) the first attempt saw,
    // even if the app uploaded a new context in the meantime.
    let pack = ctx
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
                // Catalogued (non-hot) declarations are not exposed to the provider
                // in this phase. Fail loudly rather than letting a model call a
                // schema it cannot see.
                if context.tools.len() != prefix.tools.len() {
                    return Err(AppError::ToolInvalid(format!(
                        "tool_invalid: hosted agents support up to {} inline tools; this context declares {} (mark at most {} hot or remove the rest)",
                        prefix.tools.len(),
                        context.tools.len(),
                        prefix.tools.len()
                    )));
                }
                for decl in &context.tools {
                    tools::validate_decl(decl, io.cfg.env_name == "production" || io.cfg.env_name == "prod")?;
                    tools::assert_supported_schema(&decl.schema, &format!("tools/{}", decl.name))?;
                }
                let block = crate::prompt::user_block(&user_meta, &memory);
                let user_block_hash = crate::prompt::sha256_hex(&block);
                crate::prompt::note_run_prefix(&io, context.version, &prefix, &user_block_hash)
                    .await?;
                Ok::<_, AppError>(AgentPack {
                    prefix: prefix.bytes,
                    block,
                    prefix_hash: prefix.hash,
                    user_block_hash,
                    prefix_tokens_est: prefix.tokens_est,
                    context_version: context.version,
                    legacy: context.legacy,
                    tools: context.tools,
                })
            }
        })
        .await?;

    // One system prefix + user block, then history, then the user's message. Tool
    // results are appended to the tail only — never the cached prefix.
    let mut raw: Vec<Value> = vec![json!({ "role": "system", "content": pack.prefix })];
    if !pack.block.is_empty() {
        raw.push(json!({ "role": "system", "content": pack.block }));
    }
    for (key, value) in memory.iter().take(6).rev() {
        if key.starts_with("turn.") {
            if let Some(text) = value.as_str() {
                raw.push(json!({ "role": "assistant", "content": text }));
            }
        }
    }
    raw.push(json!({ "role": "user", "content": message }));

    let tools_by_name: std::collections::HashMap<String, ToolDecl> = pack
        .tools
        .iter()
        .cloned()
        .map(|t| (t.name.clone(), t))
        .collect();
    let provider_tools = tools::provider_tools(&pack.tools);
    let max_rounds = ctx
        .run
        .input
        .get("max_rounds")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or_else(|| {
            app_cfg
                .pointer("/agent/max_rounds")
                .and_then(|v| v.as_u64())
                .unwrap_or(6) as usize
        })
        .clamp(1, 20);
    let max_tool_calls = ctx
        .run
        .input
        .get("max_tool_calls")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or_else(|| {
            app_cfg
                .pointer("/agent/max_tool_calls")
                .and_then(|v| v.as_u64())
                .unwrap_or(16) as usize
        })
        .clamp(1, 100);

    let model = route_model(&ctx.cfg, &app_cfg, &source);
    let (preset, api_key) =
        crate::workflows::resolve_text_key(&ctx.pool, &ctx.cfg, &ctx.tenant, &app_cfg).await?;
    crate::workflows::ensure_llm_key(&ctx.cfg, ctx.tenant.app_id, preset, &api_key)?;
    let provider_name = preset.map(|p| p.name.clone());
    let external_user_id = tools::external_user_id(&ctx.pool, &ctx.tenant).await?;

    let mut trace: Vec<Value> = Vec::new();
    let mut final_output: Option<LlmOutput> = None;
    let mut final_text = String::new();
    let mut total_calls = 0usize;

    for round in 0..max_rounds {
        let req = LlmRequest {
            model: model.clone(),
            provider: provider_name.clone(),
            api_key: api_key.clone(),
            messages: Vec::new(),
            raw_messages: Some(raw.clone()),
            tools: provider_tools.clone(),
            tool_choice: if provider_tools.is_empty() {
                None
            } else {
                Some(json!("auto"))
            },
            temperature: app_cfg
                .pointer("/agent/temperature")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.7) as f32,
            max_tokens: app_cfg
                .pointer("/agent/max_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(1024)
                .min(u32::MAX as u64) as u32,
            task: "agent".into(),
            ..Default::default()
        };

        let step_name = format!("llm.round.{round}");
        let output = ctx
            .step(&step_name, |io| {
                let req = req.clone();
                async move {
                    let (tx, mut rx) =
                        tokio::sync::mpsc::unbounded_channel::<crate::providers::llm::LlmDelta>();
                    let pump_io = io.clone();
                    let pump = tokio::spawn(async move {
                        let mut buffered = String::new();
                        let mut last_flush = std::time::Instant::now();
                        loop {
                            match tokio::time::timeout(
                                std::time::Duration::from_millis(50),
                                rx.recv(),
                            )
                            .await
                            {
                                Ok(Some(crate::providers::llm::LlmDelta::Text(text))) => {
                                    buffered.push_str(&text);
                                    if buffered.len() >= 160
                                        || last_flush.elapsed()
                                            >= std::time::Duration::from_millis(50)
                                    {
                                        pump_io
                                            .emit("token", json!({ "delta": buffered.clone() }))
                                            .await;
                                        buffered.clear();
                                        last_flush = std::time::Instant::now();
                                    }
                                }
                                Ok(Some(crate::providers::llm::LlmDelta::ToolCall {
                                    index,
                                    id,
                                    name,
                                    arguments,
                                })) => {
                                    if !buffered.is_empty() {
                                        pump_io
                                            .emit("token", json!({ "delta": buffered.clone() }))
                                            .await;
                                        buffered.clear();
                                    }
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
                                    if !buffered.is_empty() {
                                        pump_io
                                            .emit("token", json!({ "delta": buffered.clone() }))
                                            .await;
                                    }
                                    break;
                                }
                                Err(_) => {
                                    if !buffered.is_empty() {
                                        pump_io
                                            .emit("token", json!({ "delta": buffered.clone() }))
                                            .await;
                                        buffered.clear();
                                        last_flush = std::time::Instant::now();
                                    }
                                }
                            }
                        }
                    });
                    let sink: crate::providers::llm::DeltaSink = Arc::new(move |delta| {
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
        ctx.emit(
            "model.invoked",
            json!({
                "round": round,
                "model": output.model,
                "provider": output.provider,
                "cost_micros": output.cost_micros,
                "finish_reason": output.finish_reason,
                "tool_calls": output.tool_calls.len(),
            }),
        )
        .await;

        if output.tool_calls.is_empty() {
            final_text = output.text.clone();
            final_output = Some(output);
            break;
        }
        if round + 1 >= max_rounds {
            return Err(AppError::ToolLoopExceeded(format!(
                "tool_loop_exceeded: model requested tools after {max_rounds} round(s)"
            )));
        }

        // Assistant turn carrying the tool_calls, exactly as OpenAI requires it
        // before the role:"tool" results.
        let assistant_calls: Vec<Value> = output
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": { "name": tc.function.name, "arguments": tc.function.arguments },
                })
            })
            .collect();
        raw.push(json!({
            "role": "assistant",
            "content": if output.text.is_empty() { Value::Null } else { json!(output.text) },
            "tool_calls": assistant_calls,
        }));

        // Phase 5: drain a same-round batch of safe HTTP tools concurrently. Any
        // approval, client wait or invalid call falls back to the sequential path
        // below, which owns suspension/repair semantics.
        let parallel_enabled = app_cfg
            .pointer("/agent/parallel_tools")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut planned: Vec<(usize, String, Value, ToolDecl, String, String)> = Vec::new();
        let mut parallel_ok = parallel_enabled && output.tool_calls.len() > 1;
        if parallel_ok {
            for (idx, tc) in output.tool_calls.iter().enumerate() {
                let Some(decl) = tools_by_name.get(&tc.function.name).cloned() else {
                    parallel_ok = false;
                    break;
                };
                if decl.executor() != "http" || decl.needs_approval() {
                    parallel_ok = false;
                    break;
                }
                let Ok(args) = serde_json::from_str::<Value>(&tc.function.arguments) else {
                    parallel_ok = false;
                    break;
                };
                if !args.is_object() || !tools::validate_schema(&decl.schema, &args).is_empty() {
                    parallel_ok = false;
                    break;
                }
                let stable = format!(
                    "r{round}c{idx}:{}",
                    if tc.id.is_empty() {
                        "call"
                    } else {
                        tc.id.as_str()
                    }
                );
                let step_nr = (round as i64) * 1000 + idx as i64;
                let idem = tools::idempotency_key(ctx.run.id, step_nr, &decl.name, &args);
                planned.push((idx, stable, args, decl, idem, tc.id.clone()));
            }
        }
        if parallel_ok && planned.len() > 1 {
            total_calls += planned.len();
            if total_calls > max_tool_calls {
                return Err(AppError::ToolLoopExceeded(format!(
                    "tool_loop_exceeded: run exceeded max_tool_calls ({max_tool_calls})"
                )));
            }
            let mut futures = Vec::new();
            for (idx, stable, args, decl, idem, _provider_id) in planned.clone() {
                let io = ctx.io();
                let ext = external_user_id.clone();
                futures.push(async move {
                    let outcome = execute_tool_step(
                        io, decl, round, idx, &stable, &idem, args, &ext, production, None,
                    )
                    .await;
                    (idx, stable, idem, outcome)
                });
            }
            let results = futures_util::future::join_all(futures).await;
            for (idx, stable, idem, outcome) in results {
                let tool_outcome = outcome?;
                let outcome_for_step = tool_outcome.clone();
                let step_name = format!("tool.{round}.{idx}");
                let _ = ctx
                    .step(&step_name, |_io| async move {
                        Ok::<_, AppError>(outcome_for_step)
                    })
                    .await?;
                let (tc_idx, tc) = output
                    .tool_calls
                    .iter()
                    .enumerate()
                    .find(|(i, _)| *i == idx)
                    .unwrap_or((0, &output.tool_calls[0]));
                let _ = tc_idx;
                let Some(decl) = tools_by_name.get(&tc.function.name).cloned() else {
                    continue;
                };
                let args = planned
                    .iter()
                    .find(|(i, _, _, _, _, _)| *i == idx)
                    .map(|(_, _, a, _, _, _)| a.clone())
                    .unwrap_or_else(|| json!({}));
                let status = tool_outcome
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error")
                    .to_string();
                let cost = tool_outcome
                    .get("cost_micros")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if cost > 0 {
                    ctx.invoice(cost, 0, 0);
                }
                trace.push(json!({
                    "round": round, "index": idx, "call_id": stable,
                    "tool": decl.name, "args": args, "status": status,
                    "result": tool_outcome.get("result").cloned().unwrap_or(Value::Null),
                    "error": tool_outcome.get("error").cloned().unwrap_or(Value::Null),
                    "idempotency_key": idem,
                }));
                let content = if status == "completed" {
                    match tool_outcome.get("result") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => "null".to_string(),
                    }
                } else {
                    json!({
                        "error": tool_outcome.get("error").and_then(|v| v.as_str()).unwrap_or("tool failed"),
                    })
                    .to_string()
                };
                raw.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "name": decl.name,
                    "content": content,
                }));
            }
            continue;
        }

        for (idx, tc) in output.tool_calls.iter().enumerate() {
            total_calls += 1;
            if total_calls > max_tool_calls {
                return Err(AppError::ToolLoopExceeded(format!(
                    "tool_loop_exceeded: run exceeded max_tool_calls ({max_tool_calls})"
                )));
            }
            let stable_call_id = format!(
                "r{round}c{idx}:{}",
                if tc.id.is_empty() {
                    "call"
                } else {
                    tc.id.as_str()
                }
            );
            let step_nr = (round as i64) * 1000 + idx as i64;
            let args_value: Result<Value, String> =
                serde_json::from_str::<Value>(&tc.function.arguments)
                    .map_err(|e| format!("tool_args_invalid: arguments are not valid JSON: {e}"));
            let args = match args_value {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    let msg = "tool_args_invalid: arguments must be a JSON object".to_string();
                    ctx.emit(
                        "tool.failed",
                        json!({ "call_id": stable_call_id, "tool": tc.function.name, "error": msg }),
                    )
                    .await;
                    trace.push(json!({
                        "round": round, "index": idx, "call_id": stable_call_id,
                        "tool": tc.function.name, "status": "error", "error": msg,
                    }));
                    raw.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "name": tc.function.name,
                        "content": json!({ "error": msg }).to_string(),
                    }));
                    continue;
                }
                Err(msg) => {
                    ctx.emit(
                        "tool.failed",
                        json!({ "call_id": stable_call_id, "tool": tc.function.name, "error": msg }),
                    )
                    .await;
                    trace.push(json!({
                        "round": round, "index": idx, "call_id": stable_call_id,
                        "tool": tc.function.name, "status": "error", "error": msg,
                    }));
                    raw.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "name": tc.function.name,
                        "content": json!({ "error": msg }).to_string(),
                    }));
                    continue;
                }
            };
            let Some(decl) = tools_by_name.get(&tc.function.name).cloned() else {
                let msg = format!(
                    "tool_args_invalid: unknown tool '{}' (available: {})",
                    tc.function.name,
                    tools_by_name.keys().cloned().collect::<Vec<_>>().join(", ")
                );
                ctx.emit(
                    "tool.failed",
                    json!({ "call_id": stable_call_id, "tool": tc.function.name, "error": msg }),
                )
                .await;
                trace.push(json!({
                    "round": round, "index": idx, "call_id": stable_call_id,
                    "tool": tc.function.name, "status": "error", "error": msg,
                }));
                raw.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "name": tc.function.name,
                    "content": json!({ "error": msg }).to_string(),
                }));
                continue;
            };
            let issues = tools::validate_schema(&decl.schema, &args);
            if !issues.is_empty() {
                let msg = format!("tool_args_invalid: {}", issues.join("; "));
                ctx.emit(
                    "tool.failed",
                    json!({ "call_id": stable_call_id, "tool": decl.name, "error": msg }),
                )
                .await;
                trace.push(json!({
                    "round": round, "index": idx, "call_id": stable_call_id,
                    "tool": decl.name, "args": args, "status": "error", "error": msg,
                }));
                raw.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "name": decl.name,
                    "content": json!({ "error": msg }).to_string(),
                }));
                continue;
            }
            let idem = tools::idempotency_key(ctx.run.id, step_nr, &decl.name, &args);

            // Human approval gate before any network/effect. The approval is its
            // own journaled step so it survives app close and replay.
            let mut approval_step: Option<String> = None;
            if decl.needs_approval() {
                let ap_step = format!("tool.{round}.{idx}.approval");
                let decision = ctx
                    .await_approval(
                        &ap_step,
                        json!({
                            "kind": "tool_approval",
                            "run_id": ctx.run.id,
                            "call_id": stable_call_id,
                            "tool": decl.name,
                            "args": args,
                        }),
                        600,
                    )
                    .await?;
                approval_step = Some(ap_step);
                if decision.get("decision").and_then(|v| v.as_str()) != Some("approved") {
                    let msg = "approval_rejected: the user declined this tool call".to_string();
                    ctx.emit(
                        "tool.failed",
                        json!({ "call_id": stable_call_id, "tool": decl.name, "error": msg }),
                    )
                    .await;
                    trace.push(json!({
                        "round": round, "index": idx, "call_id": stable_call_id,
                        "tool": decl.name, "args": args, "status": "error", "error": msg,
                    }));
                    raw.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "name": decl.name,
                        "content": json!({ "error": msg }).to_string(),
                    }));
                    continue;
                }
            }

            let tool_step_name = format!("tool.{round}.{idx}");
            let call_id = stable_call_id.clone();
            let io_args = args.clone();
            let io_decl = decl.clone();
            let io_ext = external_user_id.clone();
            let tool_outcome = ctx
                .step(&tool_step_name, |io| {
                    let decl = io_decl.clone();
                    let args = io_args.clone();
                    let call_id = call_id.clone();
                    let idem = idem.clone();
                    let ext = io_ext.clone();
                    let approval_step = approval_step.clone();
                    async move {
                        execute_tool_step(
                            io,
                            decl,
                            round,
                            idx,
                            &call_id,
                            &idem,
                            args,
                            &ext,
                            production,
                            approval_step.as_deref(),
                        )
                        .await
                    }
                })
                .await?;

            let status = tool_outcome
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("error")
                .to_string();
            let cost = tool_outcome
                .get("cost_micros")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if cost > 0 {
                ctx.invoice(cost, 0, 0);
            }
            trace.push(json!({
                "round": round, "index": idx, "call_id": stable_call_id,
                "tool": decl.name, "args": args, "status": status,
                "result": tool_outcome.get("result").cloned().unwrap_or(Value::Null),
                "error": tool_outcome.get("error").cloned().unwrap_or(Value::Null),
                "idempotency_key": idem,
            }));
            let content = if status == "completed" {
                match tool_outcome.get("result") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => "null".to_string(),
                }
            } else {
                json!({
                    "error": tool_outcome.get("error").and_then(|v| v.as_str()).unwrap_or("tool failed"),
                })
                .to_string()
            };
            raw.push(json!({
                "role": "tool",
                "tool_call_id": tc.id,
                "name": decl.name,
                "content": content,
            }));
        }
    }

    let Some(output) = final_output else {
        return Err(AppError::ToolLoopExceeded(format!(
            "tool_loop_exceeded: model did not finish within {max_rounds} round(s)"
        )));
    };

    ctx.step("memory.write", |io| {
        let message = message.clone();
        let answer = final_text.clone();
        async move {
            let key = format!("turn.{}", io.run_id);
            save_memory(&io, &key, json!(answer)).await?;
            save_memory(&io, "last_user_message", json!(message)).await?;
            Ok::<_, AppError>(true)
        }
    })
    .await?;

    Ok(json!({
        "text": final_text,
        "tool_calls": trace,
        "rounds": trace.iter().map(|t| t.get("round").and_then(|v| v.as_i64()).unwrap_or(0)).max().map(|r| r + 1).unwrap_or(1),
        "model": output.model,
        "provider": output.provider,
        "finish_reason": output.finish_reason,
        "app_prefix_hash": pack.prefix_hash,
        "user_block_hash": pack.user_block_hash,
        "context_version": pack.context_version,
        "usage": {
            "tokens_in": ctx.tokens_in,
            "tokens_out": ctx.tokens_out,
            "cache_read_tokens": ctx.cache_read_tokens,
            "cache_write_tokens": ctx.cache_write_tokens,
            "prefix_tokens_est": pack.prefix_tokens_est,
            "cost_micros": ctx.cost_micros,
            "rounds": max_rounds,
            "tool_calls": total_calls,
        }
    }))
}

async fn fetch_tool_row(
    io: &StepIo,
    run_id: Uuid,
    idem: &str,
) -> Result<Option<ToolRow>, AppError> {
    let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
    let row: Option<ToolRow> = sqlx::query_as(
        "select status, result, error, expires_at, attempts from tool_calls
          where run_id = $1 and idempotency_key = $2",
    )
    .bind(run_id)
    .bind(idem)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

async fn mark_tool(
    io: &StepIo,
    run_id: Uuid,
    idem: &str,
    status: &str,
    result: Option<&Value>,
    error: Option<&str>,
) -> Result<(), AppError> {
    let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
    sqlx::query(
        "update tool_calls
            set status = $3, result = coalesce($4, result), error = coalesce($5, error),
                finished_at = case when $3 in ('completed','failed','expired','indeterminate') then now() else finished_at end,
                updated_at = now()
          where run_id = $1 and idempotency_key = $2",
    )
    .bind(run_id)
    .bind(idem)
    .bind(status)
    .bind(result)
    .bind(error)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_tool_step(
    io: StepIo,
    decl: ToolDecl,
    round: usize,
    idx: usize,
    call_id: &str,
    idem: &str,
    args: Value,
    external_user_id: &str,
    production: bool,
    approval_step: Option<&str>,
) -> Result<Value, AppError> {
    let run_id = io.run_id;
    let existing = fetch_tool_row(&io, run_id, idem).await?;
    let mut was_new = false;
    let mut attempts = existing.as_ref().map(|r| r.attempts).unwrap_or(0);
    if let Some(row) = &existing {
        match row.status.as_str() {
            "completed" => {
                return Ok(json!({
                    "status": "completed",
                    "result": row.result.clone().unwrap_or(Value::Null),
                }));
            }
            "failed" => {
                return Ok(json!({
                    "status": "error",
                    "error": row.error.clone().unwrap_or_else(|| "tool failed".into()),
                }));
            }
            "indeterminate" => {
                return Err(AppError::ToolIndeterminate(format!(
                    "tool_indeterminate: tool '{}' had an unreconcilable side effect in flight; refusing to run it again",
                    decl.name
                )));
            }
            "expired" => {
                return Ok(json!({
                    "status": "error",
                    "error": "tool_expired: the tool call expired before a result arrived",
                }));
            }
            "waiting" => {
                let expired = row
                    .expires_at
                    .map(|e| e <= chrono::Utc::now())
                    .unwrap_or(false);
                if expired {
                    mark_tool(
                        &io,
                        run_id,
                        idem,
                        "expired",
                        None,
                        Some("client tool call expired"),
                    )
                    .await?;
                    io.emit(
                        "tool.failed",
                        json!({ "call_id": call_id, "tool": decl.name, "error": "tool_expired" }),
                    )
                    .await;
                    return Ok(json!({
                        "status": "error",
                        "error": "tool_expired: the client did not return a result in time",
                    }));
                }
                return Err(suspend_now(
                    format!("tool:{call_id}"),
                    row.expires_at,
                    json!({
                        "kind": "tool",
                        "run_id": run_id,
                        "call_id": call_id,
                        "tool": decl.name,
                        "args": args,
                    }),
                ));
            }
            _ => {
                // pending/running from an interrupted attempt: recover according to
                // the declaration's side-effect mode.
                match decl.mode() {
                    "unreconcilable" => {
                        mark_tool(
                            &io,
                            run_id,
                            idem,
                            "indeterminate",
                            None,
                            Some("interrupted after intent before result"),
                        )
                        .await?;
                        return Err(AppError::ToolIndeterminate(format!(
                            "tool_indeterminate: tool '{}' is unreconcilable and was in flight across a crash; refusing to execute it twice",
                            decl.name
                        )));
                    }
                    "reconcilable" if decl.executor() == "http" => {
                        match tools::reconcile_http(&io, &decl, run_id, call_id, idem, production)
                            .await
                        {
                            Ok(Some(result)) => {
                                mark_tool(&io, run_id, idem, "completed", Some(&result), None)
                                    .await?;
                                io.emit(
                                    "tool.completed",
                                    json!({ "call_id": call_id, "tool": decl.name, "result": result, "reconciled": true }),
                                )
                                .await;
                                return Ok(json!({
                                    "status": "completed",
                                    "result": result,
                                    "cost_micros": decl.cost_micros.unwrap_or(0),
                                }));
                            }
                            Ok(None) => {}
                            Err(e) if e.starts_with("tool_invalid:") => {
                                return Err(AppError::ToolInvalid(e));
                            }
                            Err(e) => {
                                return Err(AppError::ProviderError(format!(
                                    "reconcile on tool '{}' failed: {e}",
                                    decl.name
                                )));
                            }
                        }
                    }
                    "reconcilable" => { /* client tools keep the waiting state above */ }
                    _ => {}
                }
            }
        }
    }

    if existing.is_none() {
        was_new = true;
        let max_bytes = decl.max_result_bytes() as i32;
        let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
        sqlx::query(
            "insert into tool_calls
               (app_id, user_id, run_id, round, idx, call_id, tool, args, mode, executor,
                idempotency_key, status, attempts, approval_step, max_result_bytes)
             values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'pending',0,$12,$13)
             on conflict (run_id, idempotency_key) do nothing",
        )
        .bind(io.tenant.app_id)
        .bind(io.tenant.user_id)
        .bind(run_id)
        .bind(round as i32)
        .bind(idx as i32)
        .bind(call_id)
        .bind(&decl.name)
        .bind(&args)
        .bind(decl.mode())
        .bind(decl.executor())
        .bind(idem)
        .bind(approval_step)
        .bind(max_bytes)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }

    if decl.executor() == "client" {
        let timeout_ms = decl.timeout_ms.unwrap_or(300_000).clamp(1_000, 86_400_000);
        let expires = chrono::Utc::now() + chrono::Duration::milliseconds(timeout_ms as i64);
        let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
        sqlx::query(
            "update tool_calls
                set status = 'waiting', expires_at = $3, attempts = attempts + 1,
                    started_at = coalesce(started_at, now()), updated_at = now()
              where run_id = $1 and idempotency_key = $2 and status in ('pending','waiting')",
        )
        .bind(run_id)
        .bind(idem)
        .bind(expires)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if was_new || attempts == 0 {
            io.emit(
                "tool.call",
                json!({
                    "call_id": call_id,
                    "tool": decl.name,
                    "args": args,
                    "executor": "client",
                    "mode": decl.mode(),
                }),
            )
            .await;
        }
        return Err(suspend_now(
            format!("tool:{call_id}"),
            Some(expires),
            json!({
                "kind": "tool",
                "run_id": run_id,
                "call_id": call_id,
                "tool": decl.name,
                "args": args,
            }),
        ));
    }

    // HTTP tool: intent row is already committed before anything leaves the box.
    attempts += 1;
    let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
    sqlx::query(
        "update tool_calls
            set status = 'running', attempts = $3,
                started_at = coalesce(started_at, now()), updated_at = now()
          where run_id = $1 and idempotency_key = $2",
    )
    .bind(run_id)
    .bind(idem)
    .bind(attempts)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if was_new || attempts == 1 {
        io.emit(
            "tool.call",
            json!({
                "call_id": call_id,
                "tool": decl.name,
                "args": args,
                "executor": "http",
                "mode": decl.mode(),
            }),
        )
        .await;
    }

    let outcome = tools::execute_http(
        &io,
        &decl,
        run_id,
        external_user_id,
        call_id,
        idem,
        &args,
        production,
    )
    .await;
    let cost = decl.cost_micros.unwrap_or(0).max(0);
    match outcome {
        Ok(result) => {
            mark_tool(&io, run_id, idem, "completed", Some(&result), None).await?;
            meter(&io, "tool", 1.0, "call", cost).await;
            io.emit(
                "tool.completed",
                json!({ "call_id": call_id, "tool": decl.name, "result": result, "cost_micros": cost }),
            )
            .await;
            Ok(json!({ "status": "completed", "result": result, "cost_micros": cost }))
        }
        Err(e) if e.starts_with("tool_invalid:") => Err(AppError::ToolInvalid(e)),
        Err(e) => {
            mark_tool(&io, run_id, idem, "failed", None, Some(&e)).await?;
            io.emit(
                "tool.failed",
                json!({ "call_id": call_id, "tool": decl.name, "error": e }),
            )
            .await;
            Ok(json!({ "status": "error", "error": e }))
        }
    }
}
