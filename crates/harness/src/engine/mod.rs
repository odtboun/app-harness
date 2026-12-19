//! Durable execution engine.
//!
//! Runs are rows. Every completed step is a row in `run_steps`, written before the
//! next step begins. Replay reads that journal instead of re-executing, so a crash,
//! a redeploy, or an app-close resumes exactly where the run stopped, without
//! repeating side effects. Timers and human approvals suspend the run (freeing the
//! worker) and are resumed by a wake-up rather than by a blocked thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Config;
use crate::db::{self, Tenant};
use crate::providers::llm::Llm;
use crate::providers::media::Media;
use crate::state::AppState;
use crate::AppError;

pub mod worker;

pub const MAX_ATTEMPTS: i32 = 3;

/// Signal used to unwind a workflow when it must wait (timer / approval).
#[derive(Debug)]
pub struct Suspend {
    pub reason: String,
    pub wake_at: Option<chrono::DateTime<chrono::Utc>>,
    pub waiting_on: Value,
}

impl std::fmt::Display for Suspend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "suspended: {}", self.reason)
    }
}

impl std::error::Error for Suspend {}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RunRow {
    pub id: Uuid,
    pub app_id: Uuid,
    pub user_id: Uuid,
    pub workflow: String,
    pub status: String,
    pub input: Value,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub attempts: i32,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StepRow {
    pub name: String,
    pub status: String,
    pub attempt: i32,
    pub result: Option<Value>,
}

#[derive(Clone)]
pub struct StepIo {
    pub pool: PgPool,
    pub tenant: Tenant,
    pub run_id: Uuid,
    pub cfg: Arc<Config>,
    pub llm: Arc<dyn Llm>,
    pub media: Arc<dyn Media>,
    pub blobs: Arc<dyn crate::blobs::BlobStore>,
    pub events: EventWriter,
    /// 1-based attempt of the step currently executing.
    pub attempt: i32,
}

impl StepIo {
    pub async fn emit(&self, event_type: &str, data: Value) {
        if let Err(err) = self.events.emit(event_type, data).await {
            tracing::warn!(error = %err, "emit failed");
        }
    }
}

/// Writes ordered events into the run journal; the API tails the same table so
/// streaming works across processes (worker → API → phone) with replay.
#[derive(Clone)]
pub struct EventWriter {
    pub pool: PgPool,
    pub tenant: Tenant,
    pub run_id: Uuid,
    pub seq: Arc<AtomicI32>,
}

impl EventWriter {
    pub fn new(pool: PgPool, tenant: Tenant, run_id: Uuid, start_seq: i32) -> Self {
        Self {
            pool,
            tenant,
            run_id,
            seq: Arc::new(AtomicI32::new(start_seq)),
        }
    }

    pub async fn emit(&self, event_type: &str, data: Value) -> Result<i32, AppError> {
        // DB assigns the authoritative sequence; the counter is only a hint.
        let seq = db::emit_event(&self.pool, &self.tenant, self.run_id, event_type, data).await?;
        self.seq.fetch_max(seq, Ordering::SeqCst);
        Ok(seq)
    }
}

pub struct RunCtx {
    pub run: RunRow,
    pub tenant: Tenant,
    pub cfg: Arc<Config>,
    pub pool: PgPool,
    pub llm: Arc<dyn Llm>,
    pub media: Arc<dyn Media>,
    pub blobs: Arc<dyn crate::blobs::BlobStore>,
    pub events: EventWriter,
    pub steps: HashMap<String, StepRow>,
    pub cost_micros: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    /// Provider-prefix-cache reads/writes for this attempt. Disjoint from
    /// `tokens_in` — see the note on `LlmOutput`.
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cancel_after: Option<i32>,
}

impl RunCtx {
    pub fn io(&self) -> StepIo {
        StepIo {
            pool: self.pool.clone(),
            tenant: self.tenant.clone(),
            run_id: self.run.id,
            cfg: self.cfg.clone(),
            llm: self.llm.clone(),
            media: self.media.clone(),
            blobs: self.blobs.clone(),
            events: self.events.clone(),
            attempt: 0,
        }
    }

    pub async fn emit(&self, event_type: &str, data: Value) {
        if let Err(err) = self.events.emit(event_type, data).await {
            tracing::warn!(error = %err, "emit failed");
        }
    }

    pub fn invoice(&mut self, cost_micros: i64, tokens_in: i64, tokens_out: i64) {
        self.cost_micros += cost_micros;
        self.tokens_in += tokens_in;
        self.tokens_out += tokens_out;
    }

    /// Cached input tokens are not part of `tokens_in`, so they are invoiced
    /// separately: cost is already discounted by the provider adapter, and the counts
    /// are what make the caching claim measurable after the fact.
    pub fn invoice_cached(&mut self, cache_read: i64, cache_write: i64) {
        self.cache_read_tokens += cache_read;
        self.cache_write_tokens += cache_write;
    }

    /// Journaled step. If the step already completed in a previous attempt, its
    /// recorded result is returned and the body never runs (no repeated side effect).
    pub async fn step<T, F, Fut>(&mut self, name: &str, body: F) -> Result<T, AppError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(StepIo) -> Fut,
        Fut: std::future::Future<Output = Result<T, AppError>>,
    {
        if let Some(existing) = self.steps.get(name) {
            if existing.status == "completed" {
                if let Some(result) = &existing.result {
                    return serde_json::from_value(result.clone()).map_err(|e| {
                        AppError::Other(anyhow::anyhow!("journal decode for step {name}: {e}"))
                    });
                }
            }
        }
        self.assert_not_canceled().await?;
        // Budget-first, as the harness does: the ceiling is checked before a step
        // body runs, so a run stops at the boundary rather than after the spend. The
        // last step may still exceed it by its own cost — the same bound the harness
        // has, and the reason this is a guard rail rather than a guarantee.
        self.assert_budget()?;
        let attempt = self.steps.get(name).map(|s| s.attempt + 1).unwrap_or(1);
        self.mark_step_started(name, attempt).await?;
        self.emit("step.started", json!({ "step": name, "attempt": attempt }))
            .await;

        let mut io = self.io();
        io.attempt = attempt;
        let outcome = body(io).await;
        match outcome {
            Ok(value) => {
                self.commit_step(name, &value).await?;
                self.emit(
                    "step.completed",
                    json!({ "step": name, "attempt": attempt }),
                )
                .await;
                Ok(value)
            }
            Err(err) => {
                // A workflow that suspends (approval, timer, client tool) is parked,
                // not failed: the step row stays `suspended` and the body runs again
                // after the wake-up, consulting its own idempotent rows.
                if is_suspend(&err).is_some() {
                    let mut tx = db::begin(&self.pool, &self.tenant).await?;
                    sqlx::query(
                        "update run_steps set status='suspended' where run_id=$1 and name=$2",
                    )
                    .bind(self.run.id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Err(err);
                }
                self.fail_step(name, &err.to_string()).await?;
                self.emit(
                    "step.failed",
                    json!({ "step": name, "attempt": attempt, "error": err.to_string() }),
                )
                .await;
                Err(err)
            }
        }
    }

    async fn mark_step_started(&self, name: &str, attempt: i32) -> Result<(), AppError> {
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        sqlx::query(
            "insert into run_steps (run_id, app_id, user_id, name, seq, status, attempt, started_at)
             values ($1,$2,$3,$4,$5,'started',$6, now())
             on conflict (run_id, name) do update
               set status='started', attempt=$6, started_at=now(), finished_at=null, error=null",
        )
        .bind(self.run.id)
        .bind(self.tenant.app_id)
        .bind(self.run.user_id)
        .bind(name)
        .bind(self.steps.len() as i32 + 1)
        .bind(attempt)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn commit_step<T: Serialize>(&self, name: &str, value: &T) -> Result<(), AppError> {
        let value = crate::redact::value(
            &serde_json::to_value(value)
                .map_err(|e| AppError::Other(anyhow::anyhow!("serialize step {name}: {e}")))?,
        );
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        // upsert, not update: an approval decision commits a step that was never
        // `mark_step_started` (the run was suspended, not executing). A blind UPDATE
        // silently recorded nothing, which left the journal without the approval and
        // made a replay re-ask for it.
        sqlx::query(
            "insert into run_steps (run_id, app_id, user_id, name, seq, status, attempt,
                                    result, started_at, finished_at)
             values ($1,$2,$3,$4,$5,'completed',1,$6, now(), now())
             on conflict (run_id, name) do update
               set status='completed', result=excluded.result, finished_at=now()",
        )
        .bind(self.run.id)
        .bind(self.tenant.app_id)
        .bind(self.run.user_id)
        .bind(name)
        .bind(self.steps.len() as i32 + 1)
        .bind(&value)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn fail_step(&self, name: &str, error: &str) -> Result<(), AppError> {
        // provider errors are the usual place a key leaks (a URL with a token in it)
        let error = crate::redact::text(error);
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        sqlx::query(
            "update run_steps set status='failed', error=$3, finished_at=now()
             where run_id=$1 and name=$2",
        )
        .bind(self.run.id)
        .bind(name)
        .bind(error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Durable timer: journaled, so a restart does not reset the clock.
    pub async fn sleep(&mut self, name: &str, seconds: i64) -> Result<(), AppError> {
        if let Some(existing) = self.steps.get(name) {
            if existing.status == "completed" {
                return Ok(());
            }
            if existing.status == "suspended" {
                if let Some(wake_at) = existing
                    .result
                    .as_ref()
                    .and_then(|r| r.get("wake_at").and_then(|v| v.as_str()))
                {
                    let wake = chrono::DateTime::parse_from_rfc3339(wake_at)
                        .map(|d| d.with_timezone(&chrono::Utc))
                        .unwrap_or_else(|_| chrono::Utc::now());
                    if chrono::Utc::now() < wake {
                        return Err(suspend_now(
                            format!("sleep:{name}"),
                            Some(wake),
                            json!({ "kind": "timer", "step": name }),
                        ));
                    }
                }
                self.commit_step(name, &json!({ "slept": true })).await?;
                self.emit("step.completed", json!({ "step": name })).await;
                return Ok(());
            }
        }
        let wake_at = chrono::Utc::now() + chrono::Duration::seconds(seconds);
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        sqlx::query(
            "insert into run_steps (run_id, app_id, user_id, name, seq, status, attempt, result, started_at)
             values ($1,$2,$3,$4,$5,'suspended',1,$6, now())
             on conflict (run_id, name) do update
               set status='suspended', result=$6, started_at=now()",
        )
        .bind(self.run.id)
        .bind(self.tenant.app_id)
        .bind(self.run.user_id)
        .bind(name)
        .bind(self.steps.len() as i32 + 1)
        .bind(json!({ "wake_at": wake_at.to_rfc3339() }))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Err(suspend_now(
            format!("sleep:{name}"),
            Some(wake_at),
            json!({ "kind": "timer", "step": name }),
        ))
    }

    /// Human-in-the-loop gate. Creates an approval row, notifies the user, and
    /// suspends. Resumes only after a decided approval, and the decision is journaled.
    pub async fn await_approval(
        &mut self,
        step: &str,
        payload: Value,
        timeout_seconds: i64,
    ) -> Result<Value, AppError> {
        if let Some(existing) = self.steps.get(step) {
            if existing.status == "completed" {
                return Ok(existing.result.clone().unwrap_or(json!({})));
            }
        }
        // Is there a decided approval already?
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        let decision: Option<(String, Option<String>)> = sqlx::query_as(
            "select status, note from approvals
             where run_id = $1 and step = $2 and status in ('approved','rejected')
             order by created_at desc limit 1",
        )
        .bind(self.run.id)
        .bind(step)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        if let Some((status, note)) = decision {
            let value = json!({ "decision": status, "note": note });
            self.commit_step(step, &value).await?;
            self.emit("step.completed", json!({ "step": step })).await;
            return Ok(value);
        }

        // First pass: create the pending approval (idempotent per run+step) and suspend.
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        let existing_approval: Option<Uuid> = sqlx::query_scalar(
            "select id from approvals where run_id = $1 and step = $2 and status = 'pending' limit 1",
        )
        .bind(self.run.id)
        .bind(step)
        .fetch_optional(&mut *tx)
        .await?;
        let approval_id = match existing_approval {
            Some(id) => id,
            None => {
                let id: Uuid = sqlx::query_scalar(
                    "insert into approvals (run_id, app_id, user_id, step, payload)
                     values ($1,$2,$3,$4,$5) returning id",
                )
                .bind(self.run.id)
                .bind(self.tenant.app_id)
                .bind(self.run.user_id)
                .bind(step)
                .bind(&payload)
                .fetch_one(&mut *tx)
                .await?;
                id
            }
        };
        tx.commit().await?;

        self.emit(
            "run.needs_input",
            json!({
                "approval_id": approval_id,
                "step": step,
                "payload": payload,
                "expires_at": (chrono::Utc::now() + chrono::Duration::seconds(timeout_seconds)).to_rfc3339(),
            }),
        )
        .await;
        crate::signals::notify_user(
            &self.cfg,
            &self.pool,
            &self.tenant,
            Some(self.run.id),
            "Ready for your approval",
            "Your agent finished the work and is waiting for a yes/no.",
            json!({ "run_id": self.run.id, "approval_id": approval_id, "type": "approval" }),
        )
        .await;

        let wake_at = chrono::Utc::now() + chrono::Duration::seconds(timeout_seconds);
        Err(suspend_now(
            format!("approval:{step}"),
            Some(wake_at),
            json!({ "kind": "approval", "step": step, "approval_id": approval_id }),
        ))
    }

    /// The per-run money ceiling: `input.budget.max_cost_usd`, in integer micro-USD
    /// so a comparison is exact. Absent means no ceiling; the existing monthly/daily
    /// quotas still apply either way.
    pub fn budget_ceiling_micros(&self) -> Option<i64> {
        self.run
            .input
            .pointer("/budget/max_cost_usd")
            .and_then(|v| v.as_f64())
            .map(|usd| (usd * 1_000_000.0).round() as i64)
    }

    fn assert_budget(&self) -> Result<(), AppError> {
        let Some(ceiling) = self.budget_ceiling_micros() else {
            return Ok(());
        };
        // `>=`, not `>`: a ceiling of zero must spend zero, and a run that has reached
        // its ceiling must not start another step. This is why the check is "reached"
        // and not "exceeded".
        if self.cost_micros >= ceiling {
            return Err(AppError::QuotaExceeded(format!(
                "budget_exceeded: this run has spent {}µ$ of its {}µ$ ceiling",
                self.cost_micros, ceiling
            )));
        }
        Ok(())
    }

    /// Refuse a **predictable** spend before it is submitted. A media call is
    /// unit × quantity and known up front, and a generated clip cannot be un-bought, so the
    /// ceiling is compared against the estimate rather than against the spend so far. The
    /// refusal is the same `budget_exceeded` shape a caller already handles from the
    /// between-steps check.
    pub fn assert_budget_for(&self, estimate_micros: i64) -> Result<(), AppError> {
        match budget_refusal(
            self.budget_ceiling_micros(),
            self.cost_micros,
            estimate_micros,
        ) {
            Some(message) => Err(AppError::QuotaExceeded(message)),
            None => Ok(()),
        }
    }

    pub async fn assert_not_canceled(&self) -> Result<(), AppError> {
        // scoped read: an unscoped query is filtered by RLS and would always look "not canceled"
        let mut tx = db::begin(&self.pool, &self.tenant).await?;
        let status: Option<String> = sqlx::query_scalar("select status from runs where id = $1")
            .bind(self.run.id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        if status.as_deref() == Some("canceled") {
            return Err(AppError::Conflict("run canceled".into()));
        }
        Ok(())
    }
}

pub fn suspend_now(
    reason: String,
    wake_at: Option<chrono::DateTime<chrono::Utc>>,
    waiting_on: Value,
) -> AppError {
    AppError::Other(anyhow::Error::new(Suspend {
        reason,
        wake_at,
        waiting_on,
    }))
}

pub fn is_suspend(err: &AppError) -> Option<&Suspend> {
    match err {
        AppError::Other(inner) => inner.downcast_ref::<Suspend>(),
        _ => None,
    }
}

/// The ceiling decision for a spend that has not happened yet, kept free of the run so it
/// can be asserted without a database. `None` means "no ceiling configured", which is a
/// different thing from a ceiling of zero — and a ceiling of zero buys nothing.
pub fn budget_refusal(
    ceiling_micros: Option<i64>,
    spent_micros: i64,
    estimate_micros: i64,
) -> Option<String> {
    let ceiling = ceiling_micros?;
    let total = spent_micros.saturating_add(estimate_micros);
    if total <= ceiling {
        return None;
    }
    Some(format!(
        "budget_exceeded: this call would cost {estimate_micros}µ$ on top of {spent_micros}µ$ \
         spent, past the run's {ceiling}µ$ ceiling"
    ))
}

/// Load the journal for a run and build the execution context.
pub async fn load_ctx(state: &AppState, run: RunRow) -> Result<RunCtx, AppError> {
    let tenant = Tenant::user(run.app_id, run.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<StepRow> = sqlx::query_as(
        "select name, status, attempt, result from run_steps where run_id = $1 order by seq",
    )
    .bind(run.id)
    .fetch_all(&mut *tx)
    .await?;
    let max_seq: Option<i32> =
        sqlx::query_scalar("select max(seq) from run_events where run_id = $1")
            .bind(run.id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    tx.commit().await?;

    Ok(RunCtx {
        run: run.clone(),
        tenant: tenant.clone(),
        cfg: state.cfg.clone(),
        pool: state.pool.clone(),
        llm: state.llm.clone(),
        media: state.media.clone(),
        blobs: state.blobs.clone(),
        events: EventWriter::new(state.pool.clone(), tenant, run.id, max_seq.unwrap_or(0)),
        steps: rows.into_iter().map(|r| (r.name.clone(), r)).collect(),
        cost_micros: 0,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cancel_after: None,
    })
}
