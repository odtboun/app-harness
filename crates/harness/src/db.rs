use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The tenant a database unit of work is allowed to see.
///
/// Every tenant-scoped query runs inside a transaction whose `app.*` GUCs are set,
/// and the tables carry `FORCE ROW LEVEL SECURITY` policies that compare against
/// those GUCs. A handler cannot widen its own scope: the JWT is the only source of
/// `app_id` / `user_id`, and Postgres refuses rows outside it.
#[derive(Clone, Debug)]
pub struct Tenant {
    pub app_id: Uuid,
    pub user_id: Option<Uuid>,
    /// Trusted runtime/admin scope: all users inside ONE app, never across apps.
    pub app_scope: bool,
}

impl Tenant {
    pub fn user(app_id: Uuid, user_id: Uuid) -> Self {
        Self {
            app_id,
            user_id: Some(user_id),
            app_scope: false,
        }
    }

    pub fn app(app_id: Uuid) -> Self {
        Self {
            app_id,
            user_id: None,
            app_scope: true,
        }
    }

    pub fn require_user_id(&self) -> Result<Uuid, crate::AppError> {
        self.user_id
            .ok_or_else(|| crate::AppError::Forbidden("user scope required".into()))
    }
}

pub async fn connect(url: &str) -> anyhow::Result<PgPool> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(24)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(url)
        .await?;
    Ok(pool)
}

pub async fn migrate(pool: &PgPool, app_password: Option<&str>) -> anyhow::Result<()> {
    // Ordered, idempotent DDL. Applied as the admin role (role creation + grants).
    //
    // NOTE: this list is explicit and there is no applied-migrations table — every
    // file is replayed on every run. A new migration therefore needs two things: the
    // file, and a line here. Forgetting the line looks like success ("migrations
    // applied") while the schema is unchanged, which is exactly the failure this
    // comment exists to prevent.
    for sql in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_roles.sql"),
        include_str!("../migrations/0003_signals.sql"),
        include_str!("../migrations/0004_workbench.sql"),
        include_str!("../migrations/0005_stage0.sql"),
        include_str!("../migrations/0006_harness_contract.sql"),
        include_str!("../migrations/0007_fairness.sql"),
        include_str!("../migrations/0008_byok.sql"),
        include_str!("../migrations/0009_cloud_quotas.sql"),
        include_str!("../migrations/0010_lifecycle.sql"),
        include_str!("../migrations/0011_agent_tools.sql"),
    ] {
        sqlx::raw_sql(sql).execute(pool).await?;
    }
    // The role is created with a development password so the sandbox works out of
    // the box. A real deployment must rotate it, or every database in the world
    // shares the same credential.
    if let Some(password) = app_password {
        sqlx::raw_sql("alter role harness_app with password $1")
            .execute(pool)
            .await
            .ok();
        // raw_sql has no bind parameters; use a quoted literal instead
        let escaped = password.replace('\'', "''");
        sqlx::query(&format!("alter role harness_app with password '{escaped}'"))
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn begin(
    pool: &PgPool,
    tenant: &Tenant,
) -> Result<Transaction<'static, Postgres>, crate::AppError> {
    let mut tx = pool.begin().await?;
    set_scope(&mut tx, tenant).await?;
    Ok(tx)
}

pub async fn set_scope(
    tx: &mut Transaction<'static, Postgres>,
    tenant: &Tenant,
) -> Result<(), crate::AppError> {
    sqlx::query(
        "select set_config('app.app_id', $1, true), \
                set_config('app.user_id', $2, true), \
                set_config('app.scope', $3, true)",
    )
    .bind(tenant.app_id.to_string())
    .bind(tenant.user_id.map(|u| u.to_string()).unwrap_or_default())
    .bind(if tenant.app_scope { "app" } else { "user" })
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Append one event to a run's journal stream. Committed immediately so a
/// streaming client sees it without waiting for the run to finish.
pub async fn emit_event(
    pool: &PgPool,
    tenant: &Tenant,
    run_id: Uuid,
    event_type: &str,
    data: Value,
) -> Result<i32, crate::AppError> {
    let mut tx = begin(pool, tenant).await?;
    let seq = emit_event_in(&mut tx, tenant, run_id, event_type, data).await?;
    tx.commit().await?;
    Ok(seq)
}

/// Append one event inside a transaction the caller already holds.
///
/// This exists for the terminal events. A run whose `status` says `completed` while its
/// `run.completed` event is still uncommitted is a run that two different consumers can disagree
/// about: the SSE tail reads `(events, is_terminal(status))` in one snapshot and can see a
/// finished run with nothing left to deliver, so the stream closes without the finish reason or
/// the usage chunk. Writing the status and the event in one commit removes the window instead of
/// teaching every reader to work around it.
pub async fn emit_event_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: &Tenant,
    run_id: Uuid,
    event_type: &str,
    data: Value,
) -> Result<i32, crate::AppError> {
    // Parallel tool work inside one run emits events concurrently; serialize the
    // per-run sequence allocation so `max(seq)+1` cannot race into a unique-key error.
    sqlx::query("select pg_advisory_xact_lock(hashtext($1))")
        .bind(run_id.to_string())
        .execute(&mut **tx)
        .await?;
    // The journal is append-only by trigger: a secret written here is permanent.
    let data = crate::redact::value(&data);
    let seq: i32 = sqlx::query_scalar(
        "insert into run_events (run_id, app_id, user_id, seq, type, data)
         values ($1, $2, $3,
                 coalesce((select max(seq) from run_events where run_id = $1), 0) + 1,
                 $4, $5)
         returning seq",
    )
    .bind(run_id)
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(event_type)
    .bind(data)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query("select pg_notify('run_events', $1)")
        .bind(run_id.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(seq)
}

/// Hash-chained, append-only audit ledger. One advisory lock per app serializes
/// the chain so `verify` can recompute it end to end.
pub async fn ledger_append(
    pool: &PgPool,
    tenant: &Tenant,
    run_id: Option<Uuid>,
    actor: &str,
    action: &str,
    resource: &str,
    detail: Value,
) -> Result<(), crate::AppError> {
    let detail = crate::redact::value(&detail);
    // The hash chain is per APP, but reads under RLS are scoped to one user. Reading
    // the previous hash in user scope would build one interleaved chain per user and
    // make app-wide verification impossible, so the append runs in app scope: the
    // row is still attributed to the calling tenant's user, and app_id is enforced.
    let chain_scope = Tenant {
        app_id: tenant.app_id,
        user_id: tenant.user_id,
        app_scope: true,
    };
    let mut tx = begin(pool, &chain_scope).await?;
    sqlx::query("select pg_advisory_xact_lock(hashtext($1))")
        .bind(tenant.app_id.to_string())
        .execute(&mut *tx)
        .await?;
    let prev: Option<String> =
        sqlx::query_scalar("select hash from ledger where app_id = $1 order by id desc limit 1")
            .bind(tenant.app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let body = json!({
        "app_id": tenant.app_id,
        "user_id": tenant.user_id,
        "run_id": run_id,
        "actor": actor,
        "action": action,
        "resource": resource,
        "detail": detail,
    });
    let prev_hash = prev.unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(body.to_string().as_bytes());
    let hash = hex::encode(hasher.finalize());

    sqlx::query(
        "insert into ledger (app_id, user_id, run_id, actor, action, resource, detail, prev_hash, hash)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(run_id)
    .bind(actor)
    .bind(action)
    .bind(resource)
    .bind(&body["detail"])
    .bind(&prev_hash)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub fn verify_chain(rows: &[(Option<Uuid>, String, String, Value)]) -> bool {
    let mut prev = String::new();
    for (user_id, prev_hash, hash, detail) in rows {
        if prev_hash != &prev {
            return false;
        }
        let body = json!({
            "app_id": detail.get("app_id"),
            "user_id": user_id,
            "run_id": detail.get("run_id"),
            "actor": detail.get("actor"),
            "action": detail.get("action"),
            "resource": detail.get("resource"),
            "detail": detail.get("detail"),
        });
        let mut hasher = Sha256::new();
        hasher.update(prev.as_bytes());
        hasher.update(body.to_string().as_bytes());
        if hex::encode(hasher.finalize()) != *hash {
            return false;
        }
        prev = hash.clone();
    }
    true
}
