use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::sign_artifact;
use crate::db::{self, Tenant};
use crate::engine::{RunCtx, StepIo};
use crate::providers::llm::{LlmRequest, Msg};
use crate::providers::media::ImageRequest;
use crate::AppError;

pub mod agent;
pub mod chat;
pub mod model_call;
pub mod studio;
pub mod subscriptions;

/// One place that decides where an artifact's bytes live and what extension they get.
/// Attachments have no run yet, so `run_id` is optional — the row's `run_id` is nullable
/// by design (`docs/SDK_HARNESS_CONTRACT.md` §2.6).
pub fn artifact_key(
    app_id: Uuid,
    user_id: Option<Uuid>,
    run_id: Option<Uuid>,
    id: Uuid,
    content_type: &str,
) -> String {
    let ext = match content_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/wav" => "wav",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        _ => "bin",
    };
    let user = user_id
        .map(|u| u.to_string())
        .unwrap_or_else(|| "none".into());
    match run_id {
        Some(run_id) => format!("apps/{app_id}/users/{user}/runs/{run_id}/{id}.{ext}"),
        None => format!("apps/{app_id}/users/{user}/attachments/{id}.{ext}"),
    }
}

pub async fn dispatch(ctx: &mut RunCtx) -> Result<Value, AppError> {
    match ctx.run.workflow.as_str() {
        "chat" => chat::run(ctx).await,
        "agent" => agent::run(ctx).await,
        "studio_job" => studio::run(ctx).await,
        "subscription_audit" => subscriptions::run(ctx).await,
        // One capability, one binding, one journaled step (`MODEL_BINDINGS.md` §5). It
        // exists as a workflow rather than an HTTP shortcut so it inherits the journal,
        // the lease and exactly-once metering.
        "model_call" => model_call::run(ctx).await,
        other => Err(AppError::BadRequest(format!("unknown workflow: {other}"))),
    }
}

// ───────────────────────────── step helpers ────────────────────────────────

pub async fn app_config(io: &StepIo) -> Value {
    app_config_for(&io.pool, io.tenant.app_id).await
}

/// The app's config as the API also needs it outside a step (`GET /v1/models` reports the
/// app's own bindings). One query, one place, so the two views cannot drift.
pub async fn app_config_for(pool: &sqlx::PgPool, app_id: Uuid) -> Value {
    sqlx::query_scalar::<_, Value>("select config from apps where id = $1")
        .bind(app_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}))
}

/// The OpenAI-compatible text provider preset this app routes to. `config.llm.provider`
/// picks a deployment preset (`openrouter`, `fal`, or an `LLM_EXTRA_PROVIDERS` entry);
/// absent falls back to the deployment default. `None` means the deployment runs the
/// mock provider (tests/offline), where no real preset applies.
pub fn llm_preset_for<'a>(
    cfg: &'a crate::config::Config,
    app_cfg: &Value,
) -> Option<&'a crate::config::LlmPreset> {
    if !cfg.llm_provider_live() {
        return None;
    }
    let name = app_cfg
        .pointer("/llm/provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(cfg.llm.provider.as_str());
    cfg.llm_preset(name)
        .or_else(|| Some(cfg.default_llm_preset()))
}

/// The provider label reported for an app's text calls (mock when offline).
pub fn llm_provider_name(cfg: &crate::config::Config, app_cfg: &Value) -> String {
    llm_preset_for(cfg, app_cfg)
        .map(|preset| preset.name.clone())
        .unwrap_or_else(|| cfg.llm.provider.clone())
}

/// The app's text provider preset and its decrypted key for one call.
///
/// The key secret name comes from the chosen preset: `llm_api_key` for OpenRouter,
/// `fal_api_key` for Fal's OpenRouter relay (one Fal key covers text and media), or the
/// preset's own `key_secret` for an `LLM_EXTRA_PROVIDERS` entry.
pub async fn resolve_text_key<'a>(
    pool: &sqlx::PgPool,
    cfg: &'a crate::config::Config,
    tenant: &Tenant,
    app_cfg: &Value,
) -> Result<
    (
        Option<&'a crate::config::LlmPreset>,
        Option<crate::providers::llm::SecretString>,
    ),
    AppError,
> {
    let Some(preset) = llm_preset_for(cfg, app_cfg) else {
        return Ok((None, None));
    };
    let key = crate::byok::api_key(pool, cfg, tenant, &preset.key_secret).await?;
    Ok((Some(preset), key))
}

pub fn route_model(cfg: &crate::config::Config, app_cfg: &Value, source: &str) -> String {
    let preset = llm_preset_for(cfg, app_cfg);
    let cheap_sources = app_cfg
        .pointer("/routing/cheap_sources")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();
    if cheap_sources.iter().any(|s| source.eq_ignore_ascii_case(s)) {
        preset
            .map(|p| p.cheap_model.clone())
            .unwrap_or_else(|| cfg.llm.cheap_model.clone())
    } else {
        app_cfg
            .pointer("/models/default")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                preset
                    .map(|p| p.default_model.clone())
                    .unwrap_or_else(|| cfg.llm.default_model.clone())
            })
    }
}

pub async fn load_memory(io: &StepIo, limit: i64) -> Vec<(String, Value)> {
    let Ok(mut tx) = db::begin(&io.pool, &io.tenant).await else {
        return Vec::new();
    };
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "select key, value from memories where app_id = $1 and user_id = $2
         order by updated_at desc limit $3",
    )
    .bind(io.tenant.app_id)
    .bind(io.tenant.user_id)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();
    let _ = tx.commit().await;
    rows
}

pub async fn save_memory(io: &StepIo, key: &str, value: Value) -> Result<(), AppError> {
    let mut tx = db::begin(&io.pool, &io.tenant).await?;
    sqlx::query(
        "insert into memories (app_id, user_id, key, value) values ($1,$2,$3,$4)
         on conflict (app_id, user_id, key) do update set value = $4, updated_at = now()",
    )
    .bind(io.tenant.app_id)
    .bind(io.tenant.user_id)
    .bind(key)
    .bind(&value)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn store_artifact(
    io: &StepIo,
    bytes: Vec<u8>,
    content_type: &str,
    kind: &str,
    meta: Value,
) -> Result<(Uuid, String), AppError> {
    let id = Uuid::new_v4();
    let key = artifact_key(
        io.tenant.app_id,
        io.tenant.user_id,
        Some(io.run_id),
        id,
        content_type,
    );
    let size = bytes.len() as i64;
    // Enforced before the blob is written, so a full plan leaves no orphan bytes.
    crate::quota::ensure_storage(&io.pool, io.tenant.app_id, size).await?;
    // S3 (MinIO locally, S3 in prod) — the API never serves from disk directly.
    io.blobs
        .put(&key, bytes)
        .await
        .map_err(|e| AppError::Other(anyhow::anyhow!("blob put: {e}")))?;

    let mut tx = db::begin(&io.pool, &io.tenant).await?;
    sqlx::query(
        "insert into artifacts (id, app_id, user_id, run_id, kind, content_type, size, storage_key, meta)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(id)
    .bind(io.tenant.app_id)
    .bind(io.tenant.user_id)
    .bind(io.run_id)
    .bind(kind)
    .bind(content_type)
    .bind(size)
    .bind(&key)
    .bind(&meta)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    ledger(
        io,
        "agent",
        "artifact.created",
        "artifact",
        json!({ "artifact_id": id, "kind": kind, "size": size }),
    )
    .await?;

    Ok((id, key))
}

pub fn artifact_url(cfg: &crate::config::Config, app_id: Uuid, id: Uuid) -> String {
    let exp = chrono::Utc::now().timestamp() + 60 * 60 * 6;
    let sig = sign_artifact(&cfg.artifact_signing_secret, id, app_id, exp);
    format!(
        "{}/v1/artifacts/{}?a={}&sig={}",
        cfg.public_base_url, id, app_id, sig
    )
}

pub async fn ledger(
    io: &StepIo,
    actor: &str,
    action: &str,
    resource: &str,
    detail: Value,
) -> Result<(), AppError> {
    let tenant = Tenant {
        app_id: io.tenant.app_id,
        user_id: io.tenant.user_id,
        app_scope: false,
    };
    db::ledger_append(
        &io.pool,
        &tenant,
        Some(io.run_id),
        actor,
        action,
        resource,
        detail,
    )
    .await
}

/// Exactly-once external side effect: the idempotency key is unique per app, so a
/// replay after a crash returns the recorded result instead of calling again.
pub async fn apply_side_effect(
    io: &StepIo,
    kind: &str,
    idempotency_key: &str,
    result: Value,
) -> Result<(bool, Value), AppError> {
    let result = crate::redact::value(&result);
    let mut tx = db::begin(&io.pool, &io.tenant).await?;
    let inserted: Option<(Uuid, Value)> = sqlx::query_as(
        "insert into side_effects (app_id, user_id, run_id, kind, idempotency_key, status, result)
         values ($1,$2,$3,$4,$5,'applied',$6)
         on conflict (app_id, idempotency_key) do nothing
         returning id, result",
    )
    .bind(io.tenant.app_id)
    .bind(io.tenant.user_id)
    .bind(io.run_id)
    .bind(kind)
    .bind(idempotency_key)
    .bind(&result)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    match inserted {
        Some((_, recorded)) => Ok((true, recorded)),
        None => {
            let existing: Option<Value> = sqlx::query_scalar(
                "select result from side_effects where app_id = $1 and idempotency_key = $2",
            )
            .bind(io.tenant.app_id)
            .bind(idempotency_key)
            .fetch_optional(&io.pool)
            .await?;
            Ok((false, existing.unwrap_or(json!({}))))
        }
    }
}

pub async fn meter(io: &StepIo, kind: &str, quantity: f64, unit: &str, cost_micros: i64) {
    let mut tx = match db::begin(&io.pool, &io.tenant).await {
        Ok(tx) => tx,
        Err(_) => return,
    };
    let _ = sqlx::query(
        "insert into usage_records (app_id, user_id, run_id, kind, quantity, unit, cost_micros)
         values ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(io.tenant.app_id)
    .bind(io.tenant.user_id)
    .bind(io.run_id)
    .bind(kind)
    .bind(quantity)
    .bind(unit)
    .bind(cost_micros)
    .execute(&mut *tx)
    .await;
    let _ = tx.commit().await;
}

pub fn system_prompt(app_cfg: &Value, default_prompt: &str) -> String {
    app_cfg
        .pointer("/prompts/system")
        .and_then(|v| v.as_str())
        .unwrap_or(default_prompt)
        .to_string()
}

/// Fail before calling a provider when no text-provider key exists at all for the
/// selected preset: neither the app's stored secret (`preset.key_secret`) nor that
/// provider's deployment-level key. Without this the request would go out with an empty
/// key and surface as an opaque 401.
pub fn ensure_llm_key(
    cfg: &crate::config::Config,
    app_id: uuid::Uuid,
    preset: Option<&crate::config::LlmPreset>,
    key: &Option<crate::providers::llm::SecretString>,
) -> Result<(), crate::AppError> {
    let Some(preset) = preset else {
        return Ok(());
    };
    if key.is_none() && preset.api_key.trim().is_empty() {
        let hint = if preset.key_secret == "llm_api_key" {
            "sk-…"
        } else {
            "your provider key"
        };
        return Err(crate::AppError::model_unsupported(format!(
            "no text provider key for this app: store your {} key (BYOK) with \
             PUT {}/v1/admin/apps/{}/secrets/{}, header x-secret-key, body {{\"value\":\"{hint}\"}}",
            preset.name,
            cfg.public_base_url.trim_end_matches('/'),
            app_id,
            preset.key_secret
        )));
    }
    Ok(())
}

/// Fail before calling a media provider when no media-provider key exists at all:
/// neither the app's stored `fal_api_key` nor a deployment-level `FAL_KEY`. Same idea as
/// `ensure_llm_key` — a typed 422 naming the secrets endpoint, never an empty-key vendor 401.
pub fn ensure_media_key(
    cfg: &crate::config::Config,
    app_id: uuid::Uuid,
    key: &Option<crate::providers::llm::SecretString>,
) -> Result<(), crate::AppError> {
    if cfg.media.provider == "fal" && key.is_none() && cfg.media.api_key.trim().is_empty() {
        return Err(crate::AppError::model_unsupported(format!(
            "no media provider key for this app: store your Fal key (BYOK) with \
             PUT {}/v1/admin/apps/{}/secrets/fal_api_key, header x-secret-key, body {{\"value\":\"…\"}}",
            cfg.public_base_url.trim_end_matches('/'),
            app_id
        )));
    }
    Ok(())
}

pub fn request(model: String, messages: Vec<Msg>, task: &str, json_mode: bool) -> LlmRequest {
    LlmRequest {
        model,
        messages,
        temperature: 0.7,
        max_tokens: 900,
        json_mode,
        task: task.to_string(),
        attachments: Vec::new(),
        ..Default::default()
    }
}

pub fn image_request(
    prompt: String,
    negative: Option<String>,
    count: u8,
    seed: u64,
    reference: Option<crate::attachment::Attachment>,
) -> ImageRequest {
    ImageRequest {
        prompt,
        negative_prompt: negative,
        count,
        width: 768,
        height: 960,
        seed,
        variant: (seed % 4) as u8,
        reference,
    }
}

/// The provenance every generated artifact carries (`MEDIA.md` §10.4): provider, model
/// and the cost that also reaches `usage_records`.
pub fn media_meta(result: &crate::providers::media::MediaResult, extra: Value) -> Value {
    let mut meta = json!({
        "provider": result.provider,
        "model": result.model,
        "unit": result.unit,
        "cost_micros": result.cost_micros,
    });
    if let Some(width) = result.width {
        meta["width"] = json!(width);
    }
    if let Some(height) = result.height {
        meta["height"] = json!(height);
    }
    if let Some(duration_ms) = result.duration_ms {
        meta["duration_ms"] = json!(duration_ms);
    }
    if let (Some(meta), Some(extra)) = (meta.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            meta.insert(key.clone(), value.clone());
        }
    }
    meta
}
