use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct MemoryUpsert {
    pub key: String,
    pub value: Value,
}

pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('key', key, 'value', value, 'updated_at', updated_at)
         from memories where app_id = $1 and user_id = $2 order by updated_at desc limit 50",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "memories": rows, "user_id": user.user_id })))
}

pub async fn upsert(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<MemoryUpsert>,
) -> Result<Json<Value>, AppError> {
    if body.key.trim().is_empty() {
        return Err(AppError::BadRequest("key is required".into()));
    }
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    sqlx::query(
        "insert into memories (app_id, user_id, key, value) values ($1,$2,$3,$4)
         on conflict (app_id, user_id, key) do update set value=$4, updated_at=now()",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&body.key)
    .bind(&body.value)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "sdk",
        "memory.written",
        "memory",
        json!({ "key": body.key }),
    )
    .await
    .ok();
    Ok(Json(json!({ "ok": true })))
}

pub async fn remove(
    State(state): State<AppState>,
    user: AuthUser,
    Path(key): Path<String>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let deleted = sqlx::query("delete from memories where app_id=$1 and user_id=$2 and key=$3")
        .bind(user.app_id)
        .bind(user.user_id)
        .bind(&key)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "user",
        "memory.deleted",
        "memory",
        json!({ "key": key, "deleted": deleted }),
    )
    .await
    .ok();
    Ok(Json(json!({ "deleted": deleted })))
}
