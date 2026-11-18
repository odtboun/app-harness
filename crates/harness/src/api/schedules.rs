//! Scheduled and recurring runs.
//!
//! A schedule is a row, not a cron job on someone's laptop: it stores the workflow,
//! the input, the trigger (cron or a fixed interval) and the next fire time. A ticker
//! claims due rows through a `security definer` function (same pattern as `claim_run`),
//! then creates one run per fire with a deterministic idempotency key, so a restarted
//! or duplicated ticker cannot create the same run twice.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use axum::extract::{Path, State};
use axum::Json;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

const WORKFLOWS: [&str; 3] = ["chat", "studio_job", "subscription_audit"];

/// (schedule id, app, user, workflow, input, cron, every_seconds, fire time)
type DueSchedule = (
    Uuid,
    Uuid,
    Uuid,
    String,
    Value,
    Option<String>,
    Option<i32>,
    DateTime<Utc>,
);

#[derive(Deserialize)]
pub struct CreateSchedule {
    pub workflow: String,
    #[serde(default)]
    pub input: Value,
    /// 5-field cron, e.g. `0 7 * * *`
    #[serde(default)]
    pub cron: Option<String>,
    /// Alternative to cron: fire every N seconds
    #[serde(default)]
    pub every_seconds: Option<i64>,
    /// First fire; defaults to the next cron occurrence, or now + interval
    #[serde(default)]
    pub start_at: Option<DateTime<Utc>>,
}

fn next_after(
    cron: Option<&str>,
    every_seconds: Option<i64>,
    from: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, AppError> {
    if let Some(expr) = cron {
        let parsed = croner::Cron::new(expr)
            .with_seconds_optional()
            .parse()
            .map_err(|e| AppError::BadRequest(format!("invalid cron '{expr}': {e}")))?;
        return Ok(parsed.find_next_occurrence(&from, false).ok());
    }
    if let Some(seconds) = every_seconds {
        if seconds < 5 {
            return Err(AppError::BadRequest(
                "every_seconds must be at least 5".into(),
            ));
        }
        return Ok(Some(from + ChronoDuration::seconds(seconds)));
    }
    Err(AppError::BadRequest(
        "provide either cron or every_seconds".into(),
    ))
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateSchedule>,
) -> Result<Json<Value>, AppError> {
    if !WORKFLOWS.contains(&body.workflow.as_str()) {
        return Err(AppError::BadRequest(format!(
            "unknown workflow '{}' (expected one of {:?})",
            body.workflow, WORKFLOWS
        )));
    }
    if body.cron.is_some() && body.every_seconds.is_some() {
        return Err(AppError::BadRequest(
            "cron and every_seconds are mutually exclusive".into(),
        ));
    }
    let now = Utc::now();
    let next_at = match body.start_at {
        Some(start) if start > now => start,
        _ => next_after(body.cron.as_deref(), body.every_seconds, now)?.ok_or_else(|| {
            AppError::BadRequest("cron expression has no future occurrence".into())
        })?,
    };
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into schedules (app_id, user_id, workflow, input, cron, every_seconds, next_at)
         values ($1,$2,$3,$4,$5,$6,$7) returning id",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&body.workflow)
    .bind(if body.input.is_null() {
        json!({})
    } else {
        body.input.clone()
    })
    .bind(&body.cron)
    .bind(body.every_seconds.map(|s| s as i32))
    .bind(next_at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(json!({
        "schedule_id": id,
        "workflow": body.workflow,
        "next_at": next_at,
        "cron": body.cron,
        "every_seconds": body.every_seconds,
    })))
}

pub async fn list(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(s) from schedules s
         where app_id = $1 and user_id = $2 order by next_at",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "schedules": rows })))
}

pub async fn remove(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let affected =
        sqlx::query("delete from schedules where id = $1 and app_id = $2 and user_id = $3")
            .bind(id)
            .bind(user.app_id)
            .bind(user.user_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    tx.commit().await?;
    if affected == 0 {
        return Err(AppError::NotFound("schedule not found".into()));
    }
    Ok(Json(json!({ "ok": true })))
}

/// The ticker. Safe to run in more than one process: the idempotency key on the
/// created run is `sched:<id>:<fire epoch>`, so a double claim creates one run.
pub async fn ticker(state: AppState) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
    loop {
        tick.tick().await;
        let due: Vec<DueSchedule> = match sqlx::query_as(
            "select id, app_id, user_id, workflow, input, cron, every_seconds, next_at
                 from claim_due_schedules(20)",
        )
        .fetch_all(&state.pool)
        .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "schedule claim failed");
                continue;
            }
        };

        for (id, app_id, user_id, workflow, input, cron, every, fire_at) in due {
            let key = format!("sched:{id}:{}", fire_at.timestamp());
            let tenant = Tenant::user(app_id, user_id);
            let mut created: Option<Uuid> = None;
            if let Ok(mut tx) = db::begin(&state.pool, &tenant).await {
                let row: Result<Option<Uuid>, _> = sqlx::query_scalar(
                    "insert into runs (app_id, user_id, workflow, input, idempotency_key)
                     values ($1,$2,$3,$4,$5)
                     on conflict (app_id, user_id, idempotency_key) where idempotency_key is not null
                     do nothing
                     returning id",
                )
                .bind(app_id)
                .bind(user_id)
                .bind(&workflow)
                .bind(&input)
                .bind(&key)
                .fetch_optional(&mut *tx)
                .await;
                if let Ok(id) = row {
                    created = id;
                    let _ = tx.commit().await;
                }
            }

            let next = next_after(cron.as_deref(), every.map(|v| v as i64), Utc::now())
                .ok()
                .flatten();
            if let Ok(mut tx) = db::begin(&state.pool, &tenant).await {
                match next {
                    Some(next_at) => {
                        let _ = sqlx::query(
                            "update schedules set next_at = $3, claimed_at = null,
                                last_run_id = coalesce($4, last_run_id),
                                runs_created = runs_created + 1
                              where id = $1 and app_id = $2",
                        )
                        .bind(id)
                        .bind(app_id)
                        .bind(next_at)
                        .bind(created)
                        .execute(&mut *tx)
                        .await;
                    }
                    None => {
                        let _ = sqlx::query(
                            "update schedules set status = 'done', claimed_at = null
                              where id = $1 and app_id = $2",
                        )
                        .bind(id)
                        .bind(app_id)
                        .execute(&mut *tx)
                        .await;
                    }
                }
                let _ = tx.commit().await;
            }
            if let Some(run_id) = created {
                let _ = db::emit_event(
                    &state.pool,
                    &tenant,
                    run_id,
                    "run.queued",
                    json!({ "workflow": workflow, "schedule_id": id }),
                )
                .await;
                tracing::info!(%run_id, %id, "scheduled run created");
            }
        }
    }
}
