use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct UsageQuery {
    pub window: Option<String>,
}

pub async fn summary(
    State(state): State<AppState>,
    user: AuthUser,
    axum::extract::Query(q): axum::extract::Query<UsageQuery>,
) -> Result<Json<Value>, AppError> {
    let window = q.window.as_deref().unwrap_or("month");
    let interval = match window {
        "day" => "date_trunc('day', now())",
        "week" => "date_trunc('week', now())",
        _ => "date_trunc('month', now())",
    };
    let tenant = Tenant::user(user.app_id, user.user_id);

    let mut tx = db::begin(&state.pool, &tenant).await?;
    let by_kind: Vec<Value> = sqlx::query_scalar(&format!(
        "select jsonb_build_object('kind', kind, 'quantity', coalesce(sum(quantity),0),
            'cost_micros', coalesce(sum(cost_micros),0)::bigint, 'events', count(*))
         from usage_records
         where app_id = $1 and user_id = $2 and created_at >= {interval}
         group by kind order by kind"
    ))
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    // Media is not priced in tokens: `image`, `second`, `minute`, `kchar` are the units
    // the media providers bill in (MEDIA.md §8), so the same window is also reported by
    // (kind, unit) — a dashboard that only saw "media: 2" could not explain the bill.
    let by_unit: Vec<Value> = sqlx::query_scalar(&format!(
        "select jsonb_build_object('kind', kind, 'unit', unit,
            'quantity', coalesce(sum(quantity),0),
            'cost_micros', coalesce(sum(cost_micros),0)::bigint, 'events', count(*))
         from usage_records
         where app_id = $1 and user_id = $2 and created_at >= {interval}
         group by kind, unit order by kind, unit"
    ))
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    let total_cost: i64 = sqlx::query_scalar(&format!(
        "select coalesce(sum(cost_micros),0)::bigint from usage_records
         where app_id=$1 and user_id=$2 and created_at >= {interval}"
    ))
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await?;
    let protected_users: i64 = sqlx::query_scalar(&format!(
        "select count(distinct user_id) from usage_records
         where app_id=$1 and kind='protected_user' and created_at >= {interval}"
    ))
    .bind(user.app_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let app_cfg: Value = sqlx::query_scalar("select config from apps where id=$1")
        .bind(user.app_id)
        .fetch_optional(&state.pool)
        .await?
        .unwrap_or_else(|| json!({}));

    let mut app_tx = db::begin(&state.pool, &Tenant::app(user.app_id)).await?;
    let app_spend: i64 = sqlx::query_scalar(&format!(
        "select coalesce(sum(cost_micros),0)::bigint from usage_records where app_id=$1 and created_at >= {interval}"
    ))
    .bind(user.app_id)
    .fetch_one(&mut *app_tx)
    .await?;
    let runs_this_month: i64 = sqlx::query_scalar(
        "select count(*) from runs where app_id=$1 and created_at >= date_trunc('month', now())",
    )
    .bind(user.app_id)
    .fetch_one(&mut *app_tx)
    .await?;
    let storage_bytes: i64 =
        sqlx::query_scalar("select coalesce(sum(size),0)::bigint from artifacts where app_id=$1")
            .bind(user.app_id)
            .fetch_one(&mut *app_tx)
            .await?;
    app_tx.commit().await?;

    Ok(Json(json!({
        "window": window,
        "user": { "cost_micros": total_cost, "by_kind": by_kind, "by_unit": by_unit },
        "app": {
            "spend_micros": app_spend,
            "protected_users": protected_users,
            "runs_this_month": runs_this_month,
            "storage_bytes": storage_bytes,
            "storage_limit_bytes": app_cfg
                .pointer("/limits/storage_bytes")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            "limits": app_cfg.get("limits").cloned().unwrap_or(json!({})),
            "plan": app_cfg.get("plan").cloned().unwrap_or(json!("dev")),
        }
    })))
}
