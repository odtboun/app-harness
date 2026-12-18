//! `GET /v1/models` and `POST /v1/models/{capability}` — the generic model surface
//! (`app-sdk/docs/MODEL_BINDINGS.md` §5).
//!
//! Both routes read the *same* merged table: the deployment's bindings with the app's
//! `config.models` over them, by capability (§6). That is the whole point of the pair —
//! "what can this deployment do" and "what did this app just run" cannot disagree.
//!
//! Invoking is deliberately **not** a request/response shortcut: it creates a `model_call`
//! run, so the call is journaled, leased, replayable and metered like any other run. The
//! HTTP response is a 202 and a `stream_url`; the answer arrives on the run.

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::providers::binding::ModelBinding;
use crate::state::AppState;
use crate::workflows::model_call;
use crate::AppError;

/// The table one app sees. The one implementation of "deployment defaults, app overrides".
pub fn app_bindings(state: &AppState, app_cfg: &Value) -> Vec<ModelBinding> {
    ModelBinding::for_app(state.media.model_bindings(), app_cfg)
}

/// `GET /v1/models`
///
/// `available: false` plus a `reason` is how a deployment stays up when one vendor's key is
/// missing: you can always ask what the deployment can do. The reason names the **env var**,
/// never its value — this route must never leak a credential.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let app_id = app_from_headers(&state, &headers).await?;
    let app_cfg = crate::workflows::app_config_for(&state.pool, app_id).await;
    // A text preset's key lives under its own secret name (`llm_api_key`, `fal_api_key`…).
    let key = match crate::workflows::llm_preset_for(&state.cfg, &app_cfg) {
        Some(preset) => {
            crate::byok::api_key(
                &state.pool,
                &state.cfg,
                &Tenant::app(app_id),
                &preset.key_secret,
            )
            .await?
        }
        None => None,
    };
    let media_key = crate::byok::fal_api_key(&state.pool, &state.cfg, &Tenant::app(app_id)).await?;
    // One body, two shapes: OpenAI's `{object, data}` for `/v1/chat/completions` clients,
    // and the original `models` array untouched for everything already reading it.
    Ok(Json(crate::api::openai::models_payload(
        &state,
        &app_cfg,
        &app_bindings(&state, &app_cfg),
        key.is_some(),
        media_key.is_some(),
    )))
}

/// `GET /v1/models` is read-only, so it accepts either credential: a session JWT (what the
/// App SDK sends) or the app's secret key as `Authorization: Bearer sk_…` / `x-secret-key`
/// — which is what an OpenAI-compatible client sends when it lists models.
async fn app_from_headers(state: &AppState, headers: &HeaderMap) -> Result<Uuid, AppError> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if let Some(token) = bearer {
        if let Ok(claims) = crate::auth::decode_token(&state.cfg, token) {
            if let Ok(id) = claims.app.parse::<Uuid>() {
                crate::auth::require_app_enabled(state, id).await?;
                return Ok(id);
            }
        }
    }
    let secret = headers
        .get("x-secret-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| bearer.filter(|t| t.starts_with("sk_")));
    if let Some(secret) = secret {
        let id: Option<Uuid> = sqlx::query_scalar("select id from apps where secret_key_hash = $1")
            .bind(crate::auth::hash_secret(secret))
            .fetch_optional(&state.pool)
            .await?;
        if let Some(id) = id {
            crate::auth::require_app_enabled(state, id).await?;
            return Ok(id);
        }
    }
    Err(AppError::Unauthorized(
        "missing or invalid credentials (send a session bearer token or the app secret key)".into(),
    ))
}

#[derive(Deserialize)]
pub struct InvokeModel {
    /// The caller's text: the question for understanding, the prompt for generation, the
    /// text to speak. Absent for `stt`.
    #[serde(default)]
    pub input: Option<String>,
    /// Attachment artifact ids, resolved tenant-scoped — an unknown or foreign id is a
    /// `404`, never a silently empty list.
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    /// `{aspect?, detailed?, duration_sec?, voice?}` — capability-specific, and ignored
    /// when the binding does not declare that field (§2, §3).
    #[serde(default)]
    pub params: Value,
}

/// `POST /v1/models/{capability}` → `202 {run_id, status, stream_url}`.
///
/// Everything that can be rejected is rejected **here**, before a run exists: an unknown
/// capability, a binding that cannot run, a modality the capability does not take, an
/// attachment that is not the caller's. A queued run that dies on its first step is a worse
/// error message and a wasted lease.
pub async fn invoke(
    State(state): State<AppState>,
    user: AuthUser,
    Path(capability): Path<String>,
    Json(body): Json<InvokeModel>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let capability = capability.trim().to_ascii_lowercase();
    let app_cfg = crate::workflows::app_config_for(&state.pool, user.app_id).await;
    let tenant = Tenant::user(user.app_id, user.user_id);
    let text_preset = crate::workflows::llm_preset_for(&state.cfg, &app_cfg);
    // `chat` runs on the text provider (BYOK key or deployment key), not on a media binding,
    // so it has no binding row to look up; every other capability must resolve one.
    let binding = if capability == "chat" {
        let (preset, key) =
            crate::workflows::resolve_text_key(&state.pool, &state.cfg, &tenant, &app_cfg).await?;
        crate::workflows::ensure_llm_key(&state.cfg, user.app_id, preset, &key)?;
        None
    } else {
        let table = app_bindings(&state, &app_cfg);
        let binding = table
            .iter()
            .find(|binding| binding.capability == capability)
            .cloned()
            .ok_or_else(|| {
                AppError::model_unsupported(format!(
                    "capability '{capability}' is not available on this deployment; GET /v1/models \
                     lists {} configured",
                    table.len()
                ))
            })?;
        let media_key =
            crate::byok::fal_api_key(&state.pool, &state.cfg, &Tenant::app(user.app_id)).await?;
        crate::workflows::ensure_media_key(&state.cfg, user.app_id, &media_key)?;
        if let Some(reason) = binding.unavailable_with_key(&state.cfg, media_key.is_some()) {
            return Err(AppError::model_unsupported(format!(
                "capability '{capability}' is not available: {reason}"
            )));
        }
        Some(binding)
    };
    let attachments = crate::attachment::resolve(
        &state.pool,
        &tenant,
        &state.cfg,
        state.blobs.as_ref(),
        &body.attachments,
        // An upload (`attachment`) or a previous generation can be fed back in — a media
        // result is input (MEDIA.md §6).
        &["attachment", "image", "video", "audio"],
    )
    .await?;
    crate::attachment::check_run_limits(&attachments)?;
    let prompt = body
        .input
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    model_call::check_request(&capability, prompt, &attachments)?;

    let mut input = match &binding {
        Some(binding) => json!({
            "capability": binding.capability,
            // Recorded on the run so "which model answered" is answerable from the journal,
            // even after the app's binding changes.
            "provider": binding.provider_or(state.media.provider_name()),
            "model": binding.model,
        }),
        None => {
            let default_model = text_preset
                .map(|p| p.default_model.clone())
                .unwrap_or_else(|| state.cfg.llm.default_model.clone());
            let provider = text_preset
                .map(|p| p.name.clone())
                .unwrap_or_else(|| state.cfg.llm.provider.clone());
            json!({
                "capability": "chat",
                "provider": provider,
                "model": body
                    .params
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&default_model),
            })
        }
    };
    if let Some(prompt) = prompt {
        input["input"] = json!(prompt);
    }
    if !body.params.is_null() {
        input["params"] = body.params.clone();
    }
    if !attachments.is_empty() {
        // Metadata only: no signed url, no bytes (MEDIA.md §10.2). The step mints the url.
        let mut stored = attachments.clone();
        for attachment in &mut stored {
            attachment.url = None;
            attachment.data = None;
        }
        input["attachments"] = serde_json::to_value(&stored).unwrap_or_else(|_| json!([]));
    }

    crate::api::runs::enforce_quota(&state, &tenant, &app_cfg).await?;

    let prefix = crate::prompt::active_prefix(&state.pool, &tenant).await;
    let (context_version, app_prefix_hash, prefix_tokens_est) = match &prefix {
        Some((version, packed)) => (
            Some(*version),
            Some(packed.hash.clone()),
            Some(packed.tokens_est),
        ),
        None => (None, None, None),
    };
    let config_version: i32 = sqlx::query_scalar("select config_version from apps where id = $1")
        .bind(user.app_id)
        .fetch_optional(&state.pool)
        .await?
        .unwrap_or(1);

    let mut tx = db::begin(&state.pool, &tenant).await?;
    let run_id: Uuid = sqlx::query_scalar(
        "insert into runs (app_id, user_id, workflow, input, config_version, config_snapshot,
                           context_version, app_prefix_hash, prefix_tokens_est)
         values ($1,$2,'model_call',$3,$4,$5,$6,$7,$8) returning id",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&input)
    .bind(config_version)
    .bind(&app_cfg)
    .bind(context_version)
    .bind(app_prefix_hash)
    .bind(prefix_tokens_est)
    .fetch_one(&mut *tx)
    .await?;
    let status: String = sqlx::query_scalar("select status from runs where id = $1")
        .bind(run_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    db::ledger_append(
        &state.pool,
        &tenant,
        Some(run_id),
        "sdk",
        "run.created",
        "run",
        json!({ "workflow": "model_call", "capability": capability }),
    )
    .await
    .ok();
    let _ = db::emit_event(
        &state.pool,
        &tenant,
        run_id,
        "run.queued",
        json!({ "workflow": "model_call", "capability": capability }),
    )
    .await;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "run_id": run_id,
            "status": status,
            "capability": capability,
            "stream_url": format!("{}/v1/runs/{}/events", state.cfg.public_base_url, run_id),
        })),
    ))
}
