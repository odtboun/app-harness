use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::{generate_key, hash_secret, require_app_secret, require_bootstrap_admin};
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct CreateApp {
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub config: Value,
}

pub async fn create_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateApp>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    let publishable = generate_key("pk_test_");
    let secret = generate_key("sk_test_");
    let prefix = secret.chars().take(12).collect::<String>();

    let id: Uuid = sqlx::query_scalar(
        "insert into apps (name, slug, publishable_key, secret_key_hash, secret_key_prefix, config)
         values ($1,$2,$3,$4,$5,$6) returning id",
    )
    .bind(&body.name)
    .bind(&body.slug)
    .bind(&publishable)
    .bind(hash_secret(&secret))
    .bind(&prefix)
    .bind(if body.config.is_null() {
        json!({})
    } else {
        body.config.clone()
    })
    .fetch_one(&state.pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            AppError::Conflict("slug already exists".into())
        }
        other => AppError::Sqlx(other),
    })?;

    db::ledger_append(
        &state.pool,
        &Tenant::app(id),
        None,
        "admin",
        "app.created",
        "app",
        json!({ "name": body.name, "slug": body.slug }),
    )
    .await
    .ok();

    Ok(Json(json!({
        "id": id,
        "name": body.name,
        "slug": body.slug,
        "publishable_key": publishable,
        "secret_key": secret,
        "note": "the secret key is shown once; store it server-side only"
    })))
}

/// Operator view of every app. Bootstrap-key only: this is the workbench's landing
/// page, not something a customer secret key can reach.
pub async fn list_apps(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object(
            'id', app_id, 'name', name, 'slug', slug,
            'users', users, 'runs', runs, 'waiting_runs', waiting_runs,
            'protected_users_month', protected_users_month,
            'spend_micros_month', spend_micros_month)
         from app_usage order by name",
    )
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(json!({ "apps": rows })))
}

pub async fn get_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let app: Option<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'name', name, 'slug', slug,
            'publishable_key', publishable_key, 'secret_key_prefix', secret_key_prefix,
            'config', config, 'created_at', created_at)
         from apps where id = $1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    app.map(Json)
        .ok_or_else(|| AppError::NotFound("app not found".into()))
}

#[derive(Deserialize)]
pub struct PatchApp {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub config: Option<Value>,
}

pub async fn patch_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchApp>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let touched = body
        .config
        .as_ref()
        .and_then(|c| c.as_object())
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(name) = body.name {
        sqlx::query("update apps set name = $2 where id = $1")
            .bind(id)
            .bind(name)
            .execute(&state.pool)
            .await?;
    }
    if let Some(config) = body.config {
        sqlx::query("update apps set config = config || $2 where id = $1")
            .bind(id)
            .bind(&config)
            .execute(&state.pool)
            .await?;
    }
    if !touched.is_empty() {
        db::ledger_append(
            &state.pool,
            &Tenant::app(id),
            None,
            "admin",
            "app.config_updated",
            "app",
            json!({ "keys": touched }),
        )
        .await
        .ok();
    }
    get_app(State(state), headers, Path(id)).await
}

pub async fn rotate_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let publishable = generate_key("pk_test_");
    let secret = generate_key("sk_test_");
    let prefix = secret.chars().take(12).collect::<String>();
    let epoch: i32 = sqlx::query_scalar(
        "update apps
            set publishable_key=$2, secret_key_hash=$3, secret_key_prefix=$4,
                session_epoch = session_epoch + 1
          where id=$1
      returning session_epoch",
    )
    .bind(id)
    .bind(&publishable)
    .bind(hash_secret(&secret))
    .bind(&prefix)
    .fetch_one(&state.pool)
    .await?;
    state.bump_session_epoch(id, epoch).await;

    db::ledger_append(
        &state.pool,
        &Tenant::app(id),
        None,
        "admin",
        "app.keys_rotated",
        "app",
        json!({ "session_epoch": epoch }),
    )
    .await
    .ok();

    Ok(Json(json!({
        "publishable_key": publishable,
        "secret_key": secret,
        "session_epoch": epoch,
        "note": "old keys and all live session tokens are revoked"
    })))
}

pub async fn overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let tenant = Tenant::app(id);

    let mut tx = db::begin(&state.pool, &tenant).await?;
    let users: i64 = sqlx::query_scalar("select count(*) from users where app_id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where app_id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let by_status: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('status', status, 'count', count(*))
         from runs where app_id=$1 group by status",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let spend: i64 = sqlx::query_scalar(
        "select coalesce(sum(cost_micros),0)::bigint from usage_records
         where app_id=$1 and created_at >= date_trunc('month', now())",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let protected_users: i64 = sqlx::query_scalar(
        "select count(distinct user_id) from usage_records
         where app_id=$1 and kind='protected_user' and created_at >= date_trunc('month', now())",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let pending_signals: i64 = sqlx::query_scalar(
        "select count(*) from conversion_events where app_id=$1 and status='pending'",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let delivered_signals: i64 = sqlx::query_scalar(
        "select count(*) from conversion_events where app_id=$1 and status='delivered'",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let recent: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'workflow', workflow, 'status', status,
            'created_at', created_at, 'attempts', attempts, 'cost_micros', cost_micros)
         from runs where app_id=$1 order by created_at desc limit 20",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let steps: i64 = sqlx::query_scalar("select count(*) from run_steps where app_id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    Ok(Json(json!({
        "app_id": id,
        "users": users,
        "runs": runs,
        "steps_journaled": steps,
        "runs_by_status": by_status,
        "protected_users_this_month": protected_users,
        "spend_micros_this_month": spend,
        "signals": { "pending": pending_signals, "delivered": delivered_signals },
        "recent_runs": recent,
    })))
}

/// App-wide run list (every user). Workbench/CLI surface.
pub async fn runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let limit: i64 = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    let status = q.get("status").cloned();
    let tenant = Tenant::app(id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object(
            'id', id, 'user_id', user_id, 'workflow', workflow, 'status', status,
            'attempts', attempts, 'cost_micros', cost_micros,
            'created_at', created_at, 'finished_at', finished_at,
            'error', error, 'waiting_on', waiting_on)
         from runs
         where app_id = $1 and ($2::text is null or status = $2)
         order by created_at desc limit $3",
    )
    .bind(id)
    .bind(status)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "runs": rows })))
}

/// App-wide audit ledger, optionally with chain verification.
pub async fn ledger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let limit: i64 = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .clamp(1, 1000);
    let tenant = Tenant::app(id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'user_id', user_id, 'run_id', run_id,
            'actor', actor, 'action', action, 'resource', resource, 'detail', detail,
            'hash', hash, 'created_at', created_at)
         from ledger where app_id = $1 order by id desc limit $2",
    )
    .bind(id)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let verification = if q
        .get("verify")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false)
    {
        Some(crate::api::ledger::verify(&state, id).await?)
    } else {
        None
    };
    Ok(Json(
        json!({ "entries": rows, "verification": verification }),
    ))
}

pub async fn signals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let mut tx = db::begin(&state.pool, &Tenant::app(id)).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'name', name, 'dedup_key', dedup_key,
            'source', source, 'status', status, 'attempts', attempts,
            'delivered_at', delivered_at, 'created_at', created_at, 'payload', payload)
         from conversion_events where app_id=$1 order by created_at desc limit 100",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "events": rows })))
}
