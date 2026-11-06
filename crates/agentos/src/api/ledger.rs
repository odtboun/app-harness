use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct LedgerQuery {
    pub limit: Option<i64>,
    pub run_id: Option<Uuid>,
    pub verify: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct LedgerRow {
    app_id: Uuid,
    user_id: Option<Uuid>,
    run_id: Option<Uuid>,
    actor: String,
    action: String,
    resource: String,
    detail: Value,
    prev_hash: String,
    hash: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

/// The isolation/audit proof: an append-only, hash-chained log you can hand to a
/// security reviewer, plus a `verify` mode that recomputes the chain.
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<LedgerQuery>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);

    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<LedgerRow> = match q.run_id {
        Some(run_id) => sqlx::query_as(
            "select app_id, user_id, run_id, actor, action, resource, detail, prev_hash, hash, created_at
             from ledger where app_id=$1 and user_id=$2 and run_id=$3 order by id desc limit $4",
        )
        .bind(user.app_id)
        .bind(user.user_id)
        .bind(run_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?,
        None => sqlx::query_as(
            "select app_id, user_id, run_id, actor, action, resource, detail, prev_hash, hash, created_at
             from ledger where app_id=$1 and user_id=$2 order by id desc limit $3",
        )
        .bind(user.app_id)
        .bind(user.user_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?,
    };
    tx.commit().await?;

    let entries: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "app_id": r.app_id,
                "user_id": r.user_id,
                "run_id": r.run_id,
                "actor": r.actor,
                "action": r.action,
                "resource": r.resource,
                "detail": r.detail,
                "prev_hash": r.prev_hash,
                "hash": r.hash,
                "created_at": r.created_at,
            })
        })
        .collect();

    let verification = if q.verify.unwrap_or(0) == 1 {
        Some(verify(&state, user.app_id).await?)
    } else {
        None
    };

    Ok(Json(
        json!({ "entries": entries, "verification": verification }),
    ))
}

/// Verify the app-wide chain. Operates in app scope (the chain spans users) and
/// returns only aggregates, so a user-facing verify never leaks another user's rows.
pub(crate) async fn verify(state: &AppState, app_id: Uuid) -> Result<Value, AppError> {
    let tenant = Tenant::app(app_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<LedgerRow> = sqlx::query_as(
        "select app_id, user_id, run_id, actor, action, resource, detail, prev_hash, hash, created_at
         from ledger where app_id=$1 order by id asc",
    )
    .bind(tenant.app_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut prev = String::new();
    let mut checked = 0i64;
    for row in &rows {
        if row.prev_hash != prev {
            return Ok(json!({ "valid": false, "checked": checked, "broken_at": row.hash }));
        }
        let body = json!({
            "app_id": row.app_id,
            "user_id": row.user_id,
            "run_id": row.run_id,
            "actor": row.actor,
            "action": row.action,
            "resource": row.resource,
            "detail": row.detail,
        });
        let mut hasher = Sha256::new();
        hasher.update(prev.as_bytes());
        hasher.update(body.to_string().as_bytes());
        let expected = hex::encode(hasher.finalize());
        if expected != row.hash {
            return Ok(json!({ "valid": false, "checked": checked, "broken_at": row.hash }));
        }
        prev = row.hash.clone();
        checked += 1;
    }
    Ok(json!({ "valid": true, "checked": checked, "head": prev }))
}
