use std::time::Duration;

use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::{self, Tenant};
use crate::engine::{self, is_suspend, RunRow};
use crate::signals;
use crate::state::AppState;
use crate::AppError;

/// Set on SIGTERM so worker slots stop claiming new work instead of exiting mid-run.
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn stop() {
    STOPPING.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn is_stopping() -> bool {
    STOPPING.load(std::sync::atomic::Ordering::SeqCst)
}

pub async fn spawn(state: AppState) {
    let concurrency = state.cfg.worker_concurrency.max(1);
    tracing::info!(concurrency, worker = %state.cfg.worker_id, "durable worker started");
    for i in 0..concurrency {
        let state = state.clone();
        let slot = format!("{}-{}", state.cfg.worker_id, i);
        tokio::spawn(async move { worker_loop(state, slot).await });
    }
    let s = state.clone();
    tokio::spawn(async move { signals::delivery_loop(s).await });
}

async fn worker_loop(state: AppState, slot: String) {
    loop {
        if is_stopping() {
            tracing::info!(slot = %slot, "worker slot stopping");
            return;
        }
        match claim(&state, &slot).await {
            Ok(Some(claim)) => {
                if let Err(err) = execute(&state, claim, &slot).await {
                    tracing::error!(run = %claim.0, error = %err, "run execution error");
                }
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(350)).await,
            Err(err) => {
                tracing::warn!(error = %err, "claim failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn claim(state: &AppState, worker: &str) -> anyhow::Result<Option<(Uuid, Uuid, Uuid, i32)>> {
    let row: Option<(Uuid, Uuid, Uuid, i32)> =
        sqlx::query_as("select run_id, app_id, user_id, lease_epoch from claim_run($1, $2)")
            .bind(worker)
            .bind(state.cfg.lease_seconds as i32)
            .fetch_optional(&state.pool)
            .await?;
    Ok(row)
}

async fn execute(
    state: &AppState,
    claim: (Uuid, Uuid, Uuid, i32),
    worker: &str,
) -> Result<(), AppError> {
    let (run_id, app_id, user_id, epoch) = claim;
    let tenant = Tenant::user(app_id, user_id);
    // every read is scoped: RLS refuses rows outside (app_id, user_id)
    let mut run_tx = db::begin(&state.pool, &tenant).await?;
    let run: RunRow = sqlx::query_as(
        "select id, app_id, user_id, workflow, status, input, output, error, attempts
         from runs where id = $1",
    )
    .bind(run_id)
    .fetch_one(&mut *run_tx)
    .await?;
    run_tx.commit().await?;

    if run.status == "canceled" {
        return Ok(());
    }
    // Disabled app: don't execute queued work or call any provider. The run is closed
    // with a typed error; re-enabling does not replay work that was refused.
    let disabled: Option<Option<chrono::DateTime<chrono::Utc>>> =
        sqlx::query_scalar("select disabled_at from apps where id = $1")
            .bind(app_id)
            .fetch_optional(&state.pool)
            .await?;
    if disabled.flatten().is_some() {
        let mut blocked_tx = db::begin(&state.pool, &tenant).await?;
        sqlx::query(
            "update runs set status = 'failed',
                error = 'app_disabled: app was disabled by the operator before this run started',
                finished_at = now(), updated_at = now(), lease_owner = null,
                lease_expires_at = null
             where id = $1 and lease_owner = $2 and lease_epoch = $3",
        )
        .bind(run_id)
        .bind(worker)
        .bind(epoch)
        .execute(&mut *blocked_tx)
        .await?;
        blocked_tx.commit().await?;
        return Ok(());
    }

    let mut ctx = engine::load_ctx(state, run.clone()).await?;
    let started = std::time::Instant::now();

    // keep the lease warm while the workflow runs
    let heartbeat = {
        let pool = state.pool.clone();
        let worker = worker.to_string();
        let lease_seconds = state.cfg.lease_seconds as i32;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let res = sqlx::query(
                    "update runs set lease_expires_at = now() + make_interval(secs => $4)
                     where id = $1 and lease_owner = $2 and lease_epoch = $3",
                )
                .bind(run_id)
                .bind(&worker)
                .bind(epoch)
                .bind(lease_seconds)
                .execute(&pool)
                .await;
                if res.map(|r| r.rows_affected()).unwrap_or(0) == 0 {
                    break; // lease lost
                }
            }
        })
    };

    let outcome = crate::workflows::dispatch(&mut ctx).await;
    heartbeat.abort();

    match outcome {
        Ok(output) => {
            let cost = ctx.cost_micros;
            let tokens_in = ctx.tokens_in;
            let tokens_out = ctx.tokens_out;
            let cache_read = ctx.cache_read_tokens;
            let cache_write = ctx.cache_write_tokens;

            // the run's output is journaled forever; scrub it at the boundary
            let output = crate::redact::value(&output);
            let mut tx = db::begin(&state.pool, &tenant).await?;
            let updated = sqlx::query(
                "update runs set status = 'completed', output = $3, finished_at = now(),
                    updated_at = now(), lease_owner = null, lease_expires_at = null,
                    wake_at = null, waiting_on = null,
                    cost_micros = cost_micros + $4, tokens_in = tokens_in + $5,
                    tokens_out = tokens_out + $6, error = null,
                    cache_read_tokens = cache_read_tokens + $8,
                    cache_write_tokens = cache_write_tokens + $9
                 where id = $1 and lease_owner = $2 and lease_epoch = $7 and status = 'running'",
            )
            .bind(run_id)
            .bind(worker)
            .bind(&output)
            .bind(cost)
            .bind(tokens_in)
            .bind(tokens_out)
            .bind(epoch)
            .bind(cache_read)
            .bind(cache_write)
            .execute(&mut *tx)
            .await?;

            if updated.rows_affected() == 0 {
                tracing::warn!(run = %run_id, "lease lost before commit; result discarded");
                return Ok(());
            }

            // Same commit as the status update: a reader that sees `completed` must also see the
            // event, or an SSE tail can close a finished run without ever delivering its end.
            db::emit_event_in(
                &mut tx,
                &tenant,
                run_id,
                "run.completed",
                json!({
                    "workflow": run.workflow,
                    "output": output,
                    "duration_ms": started.elapsed().as_millis() as i64,
                    "cost_micros": cost,
                }),
            )
            .await?;
            tx.commit().await?;

            meter(state, &tenant, run_id).await?;
            signals::on_run_completed(state, &tenant, run_id, &run.workflow, &output).await;
            Ok(())
        }
        Err(err) => {
            if let Some(suspend) = is_suspend(&err) {
                let mut tx = db::begin(&state.pool, &tenant).await?;
                sqlx::query(
                    "update runs set status = 'waiting', waiting_on = $3, wake_at = $4,
                        updated_at = now(), lease_owner = null, lease_expires_at = null
                     where id = $1 and lease_owner = $2 and lease_epoch = $5 and status = 'running'",
                )
                .bind(run_id)
                .bind(worker)
                .bind(&suspend.waiting_on)
                .bind(suspend.wake_at)
                .bind(epoch)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                ctx.emit(
                    "run.waiting",
                    json!({
                        "reason": suspend.reason,
                        "wake_at": suspend.wake_at.map(|d| d.to_rfc3339()),
                        "waiting_on": suspend.waiting_on,
                    }),
                )
                .await;
                return Ok(());
            }

            let attempts = run.attempts + 1;
            // Fatal errors (an unreconcilable tool whose effect is unknown, a
            // tool-loop ceiling, a malformed tool declaration) must never be
            // retried: the retry is the second side effect.
            if attempts >= engine::MAX_ATTEMPTS || err.is_fatal() {
                let mut tx = db::begin(&state.pool, &tenant).await?;
                sqlx::query(
                    "update runs set status = 'failed', error = $3, finished_at = now(),
                        updated_at = now(), attempts = $4, lease_owner = null, lease_expires_at = null
                     where id = $1 and lease_owner = $2 and lease_epoch = $5 and status = 'running'",
                )
                .bind(run_id)
                .bind(worker)
                .bind(err.to_string())
                .bind(attempts)
                .bind(epoch)
                .execute(&mut *tx)
                .await?;
                // Status and terminal event commit together — see the completed path.
                db::emit_event_in(
                    &mut tx,
                    &tenant,
                    run_id,
                    "run.failed",
                    json!({ "error": err.to_string(), "attempts": attempts }),
                )
                .await?;
                tx.commit().await?;
                signals::notify_user(
                    &state.cfg,
                    &state.pool,
                    &tenant,
                    Some(run_id),
                    "A run could not finish",
                    "We stopped after 3 attempts. Details are in the run log.",
                    json!({ "run_id": run_id, "type": "failed" }),
                )
                .await;
            } else {
                let backoff = 2i64.pow(attempts.clamp(1, 4) as u32);
                let mut tx = db::begin(&state.pool, &tenant).await?;
                sqlx::query(
                    "update runs set status = 'queued', error = $3, attempts = $4,
                        wake_at = now() + ($5 || ' seconds')::interval,
                        updated_at = now(), lease_owner = null, lease_expires_at = null
                     where id = $1 and lease_owner = $2 and lease_epoch = $6 and status = 'running'",
                )
                .bind(run_id)
                .bind(worker)
                .bind(err.to_string())
                .bind(attempts)
                .bind(backoff.to_string())
                .bind(epoch)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                ctx.emit(
                    "run.retrying",
                    json!({ "error": err.to_string(), "attempt": attempts, "backoff_s": backoff }),
                )
                .await;
            }
            Ok(())
        }
    }
}

/// Usage accrual + protected-user metering (the thing the customer is billed on).
async fn meter(state: &AppState, tenant: &Tenant, run_id: Uuid) -> Result<(), AppError> {
    let user_id = tenant.require_user_id()?;
    let mut tx = db::begin(&state.pool, tenant).await?;
    let (cost, tokens_in, tokens_out, cache_read): (i64, i32, i32, i64) = sqlx::query_as(
        "select cost_micros, tokens_in, tokens_out, cache_read_tokens from runs where id = $1",
    )
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "insert into usage_records (app_id, user_id, run_id, kind, quantity, unit, cost_micros)
         values ($1,$2,$3,'run',1,'run',$4)",
    )
    .bind(tenant.app_id)
    .bind(user_id)
    .bind(run_id)
    .bind(cost)
    .execute(&mut *tx)
    .await?;
    if tokens_out > 0 {
        sqlx::query(
            "insert into usage_records
               (app_id, user_id, run_id, kind, quantity, unit, cost_micros, cache_read_tokens)
             values ($1,$2,$3,'llm',$4,'tokens',0,$5)",
        )
        .bind(tenant.app_id)
        .bind(user_id)
        .bind(run_id)
        .bind((tokens_in + tokens_out) as f64)
        .bind(cache_read)
        .execute(&mut *tx)
        .await?;
    }
    // protected user = distinct user with >=1 run in the billing period
    sqlx::query(
        "insert into usage_records (app_id, user_id, run_id, kind, quantity, unit, cost_micros)
         select $1,$2,$3,'protected_user',1,'user',0
         where not exists (
            select 1 from usage_records
            where app_id = $1 and user_id = $2 and kind = 'protected_user'
              and created_at >= date_trunc('month', now())
         )",
    )
    .bind(tenant.app_id)
    .bind(user_id)
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn enqueue_signal(
    state: &AppState,
    tenant: &Tenant,
    run_id: Uuid,
    name: &str,
    payload: Value,
) -> Result<(), AppError> {
    let mut tx = db::begin(&state.pool, tenant).await?;
    sqlx::query(
        "insert into run_signals (run_id, app_id, user_id, name, payload, consumed)
         values ($1,$2,$3,$4,$5,false)",
    )
    .bind(run_id)
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(name)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update runs set status='queued', wake_at=now(), updated_at=now()
         where id=$1 and status='waiting'",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub fn now() -> chrono::DateTime<Utc> {
    Utc::now()
}
