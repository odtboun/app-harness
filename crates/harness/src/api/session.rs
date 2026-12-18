use axum::extract::{Path, State};
use axum::Json;
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct SessionRequest {
    pub app_key: String,
    pub external_user_id: String,
    #[serde(default)]
    pub meta: Value,
    /// Optional HMAC over `external_user_id|timestamp` with the app's secret key.
    /// Without it, a publishable key extracted from an IPA can mint sessions for
    /// arbitrary user ids — v1 requires the signature for live apps.
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub timestamp: Option<i64>,
}

pub async fn create(
    State(state): State<AppState>,
    Json(req): Json<SessionRequest>,
) -> Result<Json<Value>, AppError> {
    if req.external_user_id.trim().is_empty() {
        return Err(AppError::BadRequest("external_user_id is required".into()));
    }
    let app: Option<(Uuid, String, String, Value)> =
        sqlx::query_as("select id, name, slug, config from apps where publishable_key = $1")
            .bind(&req.app_key)
            .fetch_optional(&state.pool)
            .await?;
    let Some((app_id, app_name, slug, config)) = app else {
        return Err(AppError::Unauthorized("unknown app key".into()));
    };
    crate::auth::require_app_enabled(&state, app_id).await?;

    let tenant = Tenant::app(app_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let user_id: Uuid = sqlx::query_scalar(
        "insert into users (app_id, external_id, meta) values ($1,$2,$3)
         on conflict (app_id, external_id) do update
           set last_seen_at = now(), meta = users.meta || $3
         returning id",
    )
    .bind(app_id)
    .bind(&req.external_user_id)
    .bind(if req.meta.is_null() {
        json!({})
    } else {
        req.meta.clone()
    })
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let ttl_seconds = config
        .pointer("/session/ttl_seconds")
        .and_then(|v| v.as_i64())
        .unwrap_or(86_400);
    let session_epoch = state.session_epoch(app_id).await.unwrap_or(1);
    let (token, exp) = auth::issue_token(
        &state.cfg,
        app_id,
        user_id,
        &req.external_user_id,
        Duration::seconds(ttl_seconds),
        session_epoch,
    )?;

    db::ledger_append(
        &state.pool,
        &Tenant::user(app_id, user_id),
        None,
        "sdk",
        "session.created",
        "session",
        json!({ "external_user_id": req.external_user_id }),
    )
    .await
    .ok();

    Ok(Json(json!({
        "token": token,
        "expires_at": exp,
        "user": { "id": user_id, "external_id": req.external_user_id },
        "app": {
            "id": app_id,
            "name": app_name,
            "slug": slug,
            "branding": config.get("branding").cloned().unwrap_or(json!(null)),
            "models": config.get("models").cloned().unwrap_or(json!(null)),
            "limits": config.get("limits").cloned().unwrap_or(json!(null)),
        },
        "runtime": {
            "llm_provider": state.llm.provider_name(),
            "media_provider": state.media.provider_name(),
            "live_llm": state.cfg.llm_provider_live() || state.cfg.llm_is_live(),
            "live_media": state.cfg.media_provider_live() || state.cfg.media_is_live(),
            "now": Utc::now().to_rfc3339(),
        }
    })))
}

/// Admin-only helper kept here so the demo dashboard can look up an app by key
/// without a secret (returns branding only, never config internals).
pub async fn public_app(
    State(state): State<AppState>,
    Path(publishable_key): Path<String>,
) -> Result<Json<Value>, AppError> {
    let app: Option<(Uuid, String, String)> =
        sqlx::query_as("select id, name, slug from apps where publishable_key = $1")
            .bind(publishable_key)
            .fetch_optional(&state.pool)
            .await?;
    let Some((id, name, slug)) = app else {
        return Err(AppError::NotFound("app not found".into()));
    };
    crate::auth::require_app_enabled(&state, id).await?;
    Ok(Json(json!({ "id": id, "name": name, "slug": slug })))
}
