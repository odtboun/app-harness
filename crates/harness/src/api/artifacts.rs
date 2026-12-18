use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, Response, StatusCode};
use serde::Deserialize;
use uuid::Uuid;

use crate::auth::{verify_artifact_signature, AuthUser};
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct ArtifactQuery {
    pub a: Uuid,
    pub sig: String,
    pub download: Option<i32>,
}

/// `DELETE /v1/artifacts/{id}` — remove an artifact the calling user owns, and its blob.
///
/// This is what makes the storage quota reversible: a `storage_quota_exceeded` answer is
/// actionable because the caller can delete old artifacts and free the space. The blob is
/// removed first: if that fails the row (and its accounting) stays, so the quota never
/// claims space that is still occupied by bytes.
pub async fn delete_one(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<axum::Json<serde_json::Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let row: Option<(String, i64)> = sqlx::query_as(
        "select storage_key, size from artifacts where id = $1 and app_id = $2 and user_id = $3",
    )
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some((storage_key, size)) = row else {
        return Err(AppError::NotFound("artifact not found".into()));
    };

    state
        .blobs
        .delete(&storage_key)
        .await
        .map_err(|e| AppError::Other(anyhow::anyhow!("blob delete: {e}")))?;

    let mut tx = db::begin(&state.pool, &tenant).await?;
    sqlx::query("delete from artifacts where id = $1 and app_id = $2 and user_id = $3")
        .bind(id)
        .bind(user.app_id)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "sdk",
        "artifact.deleted",
        "artifact",
        serde_json::json!({ "artifact_id": id, "bytes": size }),
    )
    .await?;

    Ok(axum::Json(serde_json::json!({
        "deleted": true,
        "id": id,
        "freed_bytes": size,
    })))
}

/// Signed URL so a React Native <Image> can load bytes without an auth header.
pub async fn get_one(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<ArtifactQuery>,
) -> Result<Response<Body>, AppError> {
    if !verify_artifact_signature(&state.cfg.artifact_signing_secret, id, q.a, &q.sig) {
        return Err(AppError::Forbidden(
            "invalid or expired artifact signature".into(),
        ));
    }
    let tenant = Tenant::app(q.a);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "select content_type, storage_key, size from artifacts where id = $1 and app_id = $2",
    )
    .bind(id)
    .bind(q.a)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let (content_type, storage_key, size) =
        row.ok_or_else(|| AppError::NotFound("artifact not found".into()))?;

    let bytes = state
        .blobs
        .get(&storage_key)
        .await
        .map_err(|e| AppError::Other(anyhow::anyhow!("blob get: {e}")))?;

    let disposition = if q.download == Some(1) {
        "attachment"
    } else {
        "inline"
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, size.max(bytes.len() as i64))
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(
            header::CONTENT_DISPOSITION,
            format!("{disposition}; filename=\"{id}\""),
        )
        .body(Body::from(bytes))
        .map_err(|e| AppError::Other(anyhow::anyhow!("response: {e}")))
}
