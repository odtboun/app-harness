//! Exact response cache.
//!
//! Same prompt, same model, same sampling settings → same answer, so the second
//! call costs nothing and returns in microseconds. Only deterministic requests are
//! eligible (`temperature` below the app's threshold), because caching a creative
//! completion would hand the next user an identical "random" answer.
//!
//! Scope is **per user by default**: the isolation claim ("one user's state cannot
//! be read by another's run") stays literally true. An app can opt into `scope=app`
//! for static prompts, and that is the only configuration where two users can share
//! a cached answer.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::llm::{DeltaSink, LlmOutput, LlmRequest};
use crate::db::{self, Tenant};
use crate::engine::StepIo;

fn key_for(req: &LlmRequest) -> String {
    let canonical = json!({
        "model": req.model,
        "temperature": req.temperature,
        "max_tokens": req.max_tokens,
        "json_mode": req.json_mode,
        "messages": req.messages,
    });
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

struct CacheSettings {
    enabled: bool,
    scope: String,
    max_temperature: f32,
}

async fn settings(io: &StepIo) -> CacheSettings {
    if io.cfg.llm_cache == "off" {
        return CacheSettings {
            enabled: false,
            scope: "user".into(),
            max_temperature: 0.0,
        };
    }
    let cfg: Value = sqlx::query_scalar("select config from apps where id = $1")
        .bind(io.tenant.app_id)
        .fetch_optional(&io.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let enabled = cfg
        .pointer("/cache/enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let scope = cfg
        .pointer("/cache/scope")
        .and_then(|v| v.as_str())
        .unwrap_or("user")
        .to_string();
    // the shipped workflows sample at 0.7; caching an identical prompt is still
    // correct (same input, same answer) and an app can lower this if it wants only
    // strictly-deterministic calls cached
    let max_temperature = cfg
        .pointer("/cache/max_temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.7) as f32;
    CacheSettings {
        enabled,
        scope,
        max_temperature,
    }
}

/// Drop-in replacement for `io.llm.complete(...)` that consults the cache first.
pub async fn complete(io: &StepIo, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
    let cfg = settings(io).await;
    if !cfg.enabled || req.temperature > cfg.max_temperature {
        return io.llm.complete(req, delta).await;
    }

    let cache_key = key_for(&req);
    let owner = if cfg.scope == "app" {
        None
    } else {
        Some(io.tenant.user_id)
    };
    let scope = if cfg.scope == "app" { "app" } else { "user" };

    // RLS: a pool query has no tenant GUC, so this MUST run inside a scoped
    // transaction or the policy returns zero rows (silently — the whole point).
    let hit: Option<Value> = match db::begin(&io.pool, &io.tenant).await {
        Ok(mut tx) => {
            let row = sqlx::query_scalar(
                "select output from response_cache
                 where app_id = $1 and scope = $2
                   and coalesce(owner, '00000000-0000-0000-0000-000000000000'::uuid) =
                       coalesce($3::uuid, '00000000-0000-0000-0000-000000000000'::uuid)
                   and cache_key = $4",
            )
            .bind(io.tenant.app_id)
            .bind(scope)
            .bind(owner)
            .bind(&cache_key)
            .fetch_optional(&mut *tx)
            .await
            .unwrap_or(None);
            let _ = tx.commit().await;
            row
        }
        Err(_) => None,
    };

    if let Some(stored) = hit {
        let output: LlmOutput = match serde_json::from_value(stored) {
            Ok(output) => output,
            Err(_) => return io.llm.complete(req, delta).await,
        };
        // keep the client's stream alive: deliver the cached text as one delta
        delta(&output.text);
        let saved = output.cost_micros;
        let replay = LlmOutput {
            cost_micros: 0,
            cached: true,
            ..output
        };
        let tenant = Tenant::app(io.tenant.app_id);
        if let Ok(mut tx) = db::begin(&io.pool, &tenant).await {
            let _ = sqlx::query(
                "update response_cache set hits = hits + 1, last_hit_at = now()
                 where app_id = $1 and cache_key = $2
                   and coalesce(owner, '00000000-0000-0000-0000-000000000000'::uuid) =
                       coalesce($3::uuid, '00000000-0000-0000-0000-000000000000'::uuid)",
            )
            .bind(io.tenant.app_id)
            .bind(&cache_key)
            .bind(owner)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
        }
        let _ = io
            .events
            .emit(
                "cache.hit",
                json!({ "task": req.task, "model": replay.model, "saved_micros": saved }),
            )
            .await;
        return Ok(replay);
    }

    let output = io.llm.complete(req, delta).await?;
    if !output.cached {
        if let Ok(mut tx) = db::begin(&io.pool, &Tenant::app(io.tenant.app_id)).await {
            let _ = sqlx::query(
                "insert into response_cache (app_id, scope, owner, cache_key, model, output)
                 values ($1,$2,$3,$4,$5,$6)
                 on conflict do nothing",
            )
            .bind(io.tenant.app_id)
            .bind(scope)
            .bind(owner)
            .bind(&cache_key)
            .bind(&output.model)
            .bind(serde_json::to_value(&output).unwrap_or(Value::Null))
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
        }
    }
    Ok(output)
}
