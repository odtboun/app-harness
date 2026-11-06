use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'title', title, 'body', body, 'data', data,
            'read_at', read_at, 'created_at', created_at)
         from notifications where app_id=$1 and user_id=$2 order by created_at desc limit 50",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    let unread: i64 = sqlx::query_scalar(
        "select count(*) from notifications where app_id=$1 and user_id=$2 and read_at is null",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "notifications": rows, "unread": unread })))
}

pub async fn read(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    sqlx::query("update notifications set read_at = now() where id=$1 and app_id=$2 and user_id=$3")
        .bind(id)
        .bind(user.app_id)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct DeviceRegistration {
    pub platform: String,
    pub token: String,
}

pub async fn register_device(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<DeviceRegistration>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    sqlx::query(
        "insert into devices (app_id, user_id, platform, token) values ($1,$2,$3,$4)
         on conflict (app_id, token) do update set user_id = $2, platform = $3",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&body.platform)
    .bind(&body.token)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "ok": true })))
}
