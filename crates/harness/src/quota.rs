//! Per-app storage accounting and the `limits.storage_bytes` ceiling.
//!
//! Bytes live in the blob store and their size in `artifacts.size`; the source of truth
//! for the quota is therefore the sum of that column for the app. Enforcement happens
//! **before** bytes are stored (attachments at the API boundary, model artifacts inside
//! `store_artifact`) so a quota error never leaves a half-written blob behind.
//!
//! Deliberately a simple read-then-write check: at the scale of a hosted plan the quota
//! is a ceiling on abuse, not a billing meter, and overshooting by one concurrent upload
//! is cheaper than serialising every artifact write behind a lock.

use sqlx::PgPool;
use uuid::Uuid;

use crate::db::{self, Tenant};
use crate::AppError;

/// Bytes currently stored for this app.
pub async fn storage_used(pool: &PgPool, app_id: Uuid) -> Result<i64, AppError> {
    let mut tx = db::begin(pool, &Tenant::app(app_id)).await?;
    let used: i64 = sqlx::query_scalar(
        "select coalesce(sum(size), 0)::bigint from artifacts where app_id = $1",
    )
    .bind(app_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(used)
}

/// `limits.storage_bytes` for this app, or 0 when unlimited.
pub async fn storage_limit(pool: &PgPool, app_id: Uuid) -> Result<i64, AppError> {
    let cfg: Option<serde_json::Value> =
        sqlx::query_scalar("select config from apps where id = $1")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(cfg
        .and_then(|c| c.pointer("/limits/storage_bytes").and_then(|v| v.as_i64()))
        .unwrap_or(0))
}

/// Reject `extra_bytes` more storage when it would exceed the app's `limits.storage_bytes`.
/// A limit of 0 (or absent) means unlimited, which is what every self-hosted deployment
/// without a plan gets.
pub async fn ensure_storage(pool: &PgPool, app_id: Uuid, extra_bytes: i64) -> Result<(), AppError> {
    let limit = storage_limit(pool, app_id).await?;
    if limit <= 0 {
        return Ok(());
    }
    let used = storage_used(pool, app_id).await?;
    if used + extra_bytes > limit {
        return Err(AppError::StorageQuotaExceeded(format!(
            "storage quota exceeded: {used} bytes stored + {extra_bytes} bytes written > {limit} byte limit"
        )));
    }
    Ok(())
}
