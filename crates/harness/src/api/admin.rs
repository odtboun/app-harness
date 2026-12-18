use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::{
    authorize_app_operator, generate_key, hash_secret, require_app_secret, require_bootstrap_admin,
};
use crate::db::{self, Tenant};
use crate::providers::binding::ModelBinding;
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct CreateApp {
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub config: Value,
}

/// `DELETE /v1/admin/apps/{id}?confirm=<slug>` — removing a partner's deployment.
///
/// Two guards, because this is irreversible: the bootstrap admin key, and the slug echoed
/// back (a wrong id in a shell variable must not be able to destroy someone's tenant).
/// The ledger's append-only trigger allows this one path through
/// (`harness.erasure = 'on'`, transaction-local), so the audit trail goes with the app
/// instead of blocking its deletion forever.
pub async fn delete_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    let slug: Option<String> = sqlx::query_scalar("select slug from apps where id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(slug) = slug else {
        return Err(AppError::NotFound("app not found".into()));
    };
    if q.get("confirm").map(String::as_str) != Some(slug.as_str()) {
        return Err(AppError::BadRequest(format!(
            "refusing to delete '{slug}': pass ?confirm={slug}"
        )));
    }
    let mut tx = crate::db::begin(&state.pool, &Tenant::app(id)).await?;
    sqlx::query("set local harness.erasure = 'on'")
        .execute(&mut *tx)
        .await?;
    let keys: Vec<String> =
        sqlx::query_scalar("select storage_key from artifacts where app_id = $1")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    sqlx::query("delete from apps where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // Erasure includes the bytes: DB rows are gone, now remove every stored object.
    // A blob delete failure is logged and counted (never silently claimed as deleted);
    // blobs are keyed by app id so a retry or orphan sweep can find leftovers.
    let mut blobs_deleted = 0usize;
    let mut blob_errors = 0usize;
    for key in &keys {
        match state.blobs.delete(key).await {
            Ok(()) => blobs_deleted += 1,
            Err(err) => {
                blob_errors += 1;
                tracing::warn!(app = %id, key = %key, error = %err, "artifact blob delete failed during app erase");
            }
        }
    }
    tracing::warn!(app = %id, slug = %slug, artifacts = keys.len(), blobs_deleted, blob_errors, "app deleted by admin");
    Ok(Json(json!({
        "deleted": true,
        "id": id,
        "slug": slug,
        "blobs_deleted": blobs_deleted,
        "blob_errors": blob_errors,
    })))
}

/// `POST /v1/admin/apps/{id}/disable` — operator off-switch. The app and its data stay
/// intact; every customer path answers 403 `app_disabled` until `.../enable`.
/// Bumps `session_epoch` so re-enabling does not resurrect old session tokens.
pub async fn disable_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    let row: Option<(chrono::DateTime<chrono::Utc>, i32)> = sqlx::query_as(
        "update apps set disabled_at = coalesce(disabled_at, now()),
            session_epoch = session_epoch + 1
         where id = $1
         returning disabled_at, session_epoch",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((disabled_at, epoch)) = row else {
        return Err(AppError::NotFound("app not found".into()));
    };
    state.bump_session_epoch(id, epoch).await;
    tracing::warn!(app = %id, "app disabled by admin");
    Ok(Json(
        json!({ "disabled": true, "id": id, "disabled_at": disabled_at }),
    ))
}

/// `POST /v1/admin/apps/{id}/enable` — lifts the off-switch; keys/data untouched.
pub async fn enable_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    let row: Option<Option<chrono::DateTime<chrono::Utc>>> = sqlx::query_scalar(
        "update apps set disabled_at = null where id = $1 returning disabled_at",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let Some(disabled_at) = row else {
        return Err(AppError::NotFound("app not found".into()));
    };
    tracing::warn!(app = %id, "app enabled by admin");
    Ok(Json(
        json!({ "disabled": false, "id": id, "disabled_at": disabled_at }),
    ))
}

pub async fn create_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateApp>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    validate_config_models(&state, None, &body.config).await?;
    let (pk_prefix, sk_prefix) = state.cfg.key_prefixes();
    let publishable = generate_key(pk_prefix);
    let secret = generate_key(sk_prefix);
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
    authorize_app_operator(&state, id, &headers).await?;
    let app: Option<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'name', name, 'slug', slug,
            'publishable_key', publishable_key, 'secret_key_prefix', secret_key_prefix,
            'config', config, 'config_version', config_version, 'created_at', created_at)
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
    let is_operator = authorize_app_operator(&state, id, &headers).await?;
    if let Some(config) = body.config.as_ref() {
        if !is_operator {
            if let Some(obj) = config.as_object() {
                if obj.contains_key("plan") || obj.contains_key("limits") {
                    return Err(AppError::Forbidden(
                        "plan and limits can only be changed by the deployment operator (x-admin-key)".into(),
                    ));
                }
            }
        }
        validate_config_models(&state, Some(id), config).await?;
    }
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
        // every patch bumps the version, and runs record the version they ran under
        sqlx::query(
            "update apps set config = config || $2, config_version = config_version + 1 where id = $1",
        )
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

/// Strict at save (`MODEL_BINDINGS.md` §6): a binding that cannot be executed is rejected
/// with a 400 and a message that says which one and why. Forgiving at boot: a binding whose
/// key disappears later shows up as `available: false` in `GET /v1/models` instead of
/// failing every run that mentions it.
///
/// Validation looks at the **merged** config, because the update is `config || $2` in
/// Postgres: a patch that only touches `limits` must not silently bless a `models` array
/// that was already stored.
async fn validate_config_models(
    state: &AppState,
    app_id: Option<Uuid>,
    patch: &Value,
) -> Result<(), AppError> {
    let merged = match app_id {
        Some(id) => {
            let existing: Option<Value> =
                sqlx::query_scalar("select config from apps where id = $1")
                    .bind(id)
                    .fetch_optional(&state.pool)
                    .await?;
            merge_config(existing.unwrap_or_else(|| json!({})), patch)
        }
        None => patch.clone(),
    };
    if let Some(models) = merged.get("models") {
        // The message already names `config.models[i]` and the field, so it is passed
        // through as written — "which binding, and why" is the whole value of this check.
        ModelBinding::validate_overrides(models).map_err(AppError::BadRequest)?;
    }
    Ok(())
}

/// The merge Postgres performs (`config || $2`), so validation sees what would be stored.
fn merge_config(mut base: Value, patch: &Value) -> Value {
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

pub async fn rotate_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    authorize_app_operator(&state, id, &headers).await?;
    let (pk_prefix, sk_prefix) = state.cfg.key_prefixes();
    let publishable = generate_key(pk_prefix);
    let secret = generate_key(sk_prefix);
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
    authorize_app_operator(&state, id, &headers).await?;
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
    authorize_app_operator(&state, id, &headers).await?;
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
            'error', error, 'waiting_on', waiting_on,
            'context_version', context_version,
            -- why a run exists without a user session: shim traffic names its user in the
            -- request body, and unattributed traffic says so
            'user_source', input->>'user_source')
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
    authorize_app_operator(&state, id, &headers).await?;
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

/// `GET /v1/admin/apps/{id}/secrets` — names and versions, never values.
pub async fn list_secrets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let secrets = crate::byok::list(&state.pool, &Tenant::app(id))
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(json!({ "secrets": secrets })))
}

#[derive(serde::Deserialize)]
pub struct PutSecret {
    pub value: String,
}

/// `PUT /v1/admin/apps/{id}/secrets/{name}` — the value goes in, ciphertext stays.
pub async fn put_secret(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(Uuid, String)>,
    Json(body): Json<PutSecret>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let version = crate::byok::put(
        &state.pool,
        &state.cfg,
        &Tenant::app(id),
        &name,
        &body.value,
    )
    .await
    .map_err(|e| AppError::BadRequest(e.to_string()))?;
    // The ledger records that a key changed, never which key and never a prefix of it.
    db::ledger_append(
        &state.pool,
        &Tenant::app(id),
        None,
        "admin",
        "app.secret_set",
        "app_secret",
        json!({ "name": name, "key_version": version }),
    )
    .await?;
    Ok(Json(json!({ "name": name, "key_version": version })))
}

/// `POST /v1/admin/apps/{id}/secrets/{name}/verify` — can this deployment decrypt it?
///
/// The value never leaves the server; the answer is "readable" or the error. This is what
/// an operator needs after a rotation, and what a test can assert on without a plaintext.
pub async fn verify_secret(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(Uuid, String)>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    match crate::byok::get(&state.pool, &state.cfg, &Tenant::app(id), &name).await {
        Ok(Some(value)) => Ok(Json(json!({ "readable": true, "bytes": value.len() }))),
        Ok(None) => Err(AppError::NotFound(format!("no secret named '{name}'"))),
        Err(err) => Ok(Json(json!({ "readable": false, "error": err.to_string() }))),
    }
}

pub async fn delete_secret(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(Uuid, String)>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let deleted = crate::byok::delete(&state.pool, &Tenant::app(id), &name)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    if deleted {
        db::ledger_append(
            &state.pool,
            &Tenant::app(id),
            None,
            "admin",
            "app.secret_deleted",
            "app_secret",
            json!({ "name": name }),
        )
        .await?;
    }
    Ok(Json(json!({ "deleted": deleted })))
}

pub async fn signals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    authorize_app_operator(&state, id, &headers).await?;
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

/// (user, workflow, input, config snapshot, config version)
type RunSource = (Uuid, String, Value, Option<Value>, Option<i32>);

#[derive(Deserialize)]
pub struct ReplayRun {
    /// Reuse the recorded step results (default) instead of re-running the workflow.
    #[serde(default = "default_true")]
    pub use_journal: bool,
    #[serde(default)]
    pub input: Option<Value>,
}

fn default_true() -> bool {
    true
}

/// Replay a run: same workflow, same input, same config snapshot. With
/// `use_journal` (default) every completed step's recorded result is copied into the
/// new run, so the workflow resumes *after* the last committed step and the model is
/// never called again — the cheapest possible way to re-drive a failed production run.
pub async fn replay_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app_id, run_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ReplayRun>,
) -> Result<Json<Value>, AppError> {
    authorize_app_operator(&state, app_id, &headers).await?;
    let tenant = Tenant::app(app_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let src: Option<RunSource> = sqlx::query_as(
        "select user_id, workflow, input, config_snapshot, config_version
         from runs where id = $1 and app_id = $2",
    )
    .bind(run_id)
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((user_id, workflow, input, snapshot, cfg_version)) = src else {
        tx.commit().await?;
        return Err(AppError::NotFound("run not found".into()));
    };
    let input = body.input.unwrap_or(input);
    let new_id: Uuid = sqlx::query_scalar(
        "insert into runs (app_id, user_id, workflow, input, config_version,
                           config_snapshot, replayed_from)
         values ($1,$2,$3,$4,$5,$6,$7) returning id",
    )
    .bind(app_id)
    .bind(user_id)
    .bind(&workflow)
    .bind(&input)
    .bind(cfg_version)
    .bind(&snapshot)
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await?;

    let copied = if body.use_journal {
        let steps = sqlx::query(
            "insert into run_steps (run_id, app_id, user_id, name, seq, status, attempt,
                                    result, started_at, finished_at)
             select $1, app_id, user_id, name, seq, 'completed', attempt,
                    result, started_at, finished_at
               from run_steps
              where run_id = $2 and status = 'completed' and result is not null
             on conflict (run_id, name) do nothing",
        )
        .bind(new_id)
        .bind(run_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // an approval gate is state, not a step: carry the decision across so the
        // replayed run does not stop to ask the same human again
        let _ = sqlx::query(
            "insert into approvals (run_id, app_id, user_id, step, status, payload,
                                    created_at, decided_at, decided_by, note)
             select $1, app_id, user_id, step, status, payload,
                    created_at, decided_at, decided_by, note
               from approvals where run_id = $2 and status in ('approved','rejected')",
        )
        .bind(new_id)
        .bind(run_id)
        .execute(&mut *tx)
        .await;
        steps
    } else {
        0
    };
    tx.commit().await?;

    db::ledger_append(
        &state.pool,
        &tenant,
        Some(new_id),
        "admin",
        "run.replayed",
        "run",
        json!({ "source_run_id": run_id, "steps_reused": copied }),
    )
    .await
    .ok();
    db::emit_event(
        &state.pool,
        &Tenant::user(app_id, user_id),
        new_id,
        "run.replayed",
        json!({ "source_run_id": run_id, "steps_reused": copied, "use_journal": body.use_journal }),
    )
    .await
    .ok();

    Ok(Json(json!({
        "run_id": new_id,
        "source_run_id": run_id,
        "workflow": workflow,
        "steps_reused": copied,
        "stream_url": format!("{}/v1/runs/{}/events", state.cfg.public_base_url, new_id),
    })))
}

#[derive(Deserialize)]
pub struct AdminEventsQuery {
    #[serde(default)]
    pub after: Option<i32>,
}

/// Non-streaming journal read for `leftspin runs tail` (a terminal has no SSE client).
pub async fn run_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app_id, run_id)): Path<(Uuid, Uuid)>,
    axum::extract::Query(q): axum::extract::Query<AdminEventsQuery>,
) -> Result<Json<Value>, AppError> {
    authorize_app_operator(&state, app_id, &headers).await?;
    let tenant = Tenant::app(app_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let status: Option<String> =
        sqlx::query_scalar("select status from runs where id = $1 and app_id = $2")
            .bind(run_id)
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(status) = status else {
        tx.commit().await?;
        return Err(AppError::NotFound("run not found".into()));
    };
    let events: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('seq', seq, 'type', type, 'data', data, 'at', created_at)
         from run_events where run_id = $1 and seq > $2 order by seq limit 500",
    )
    .bind(run_id)
    .bind(q.after.unwrap_or(0))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(
        json!({ "run_id": run_id, "status": status, "events": events }),
    ))
}

// ── app contexts (docs/HARNESS_RUNTIME_CONTRACT.md §2.1) ──────────────────────
//
// The app context is a versioned artefact, not a mutable setting: a run records the
// version that produced it, so "the answer got worse / the bill went up" is
// answerable against an exact prompt. Uploads are normalised JSON — the CLI parses
// YAML and posts the result, so this service never needs a YAML dependency.

#[derive(Deserialize)]
pub struct PutContext {
    /// `{ system, policy, examples, tools[], playbooks{} }`
    pub spec: Value,
    /// Activate on upload. Default true — an uploaded context that nothing uses is
    /// almost never what the caller meant.
    #[serde(default)]
    pub activate: Option<bool>,
}

pub async fn put_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PutContext>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let tenant = Tenant::app(id);

    // Validate by actually packing it: a context that cannot produce a stable prefix
    // is a config error the caller must see now, not at the first user request.
    let config_hash = crate::prompt::sha256_hex(&crate::prompt::canonical_json(&body.spec));
    let context = crate::prompt::context_from_spec(&body.spec, 0, &config_hash);
    let prefix = crate::prompt::app_prefix(&context).map_err(AppError::BadRequest)?;

    let mut tx = db::begin(&state.pool, &tenant).await?;

    // Uploading the same bytes twice must not burn a version: a version number is
    // what a run is attributed to, and spurious versions make that attribution lie.
    let existing: Option<(i32, i32)> = sqlx::query_as(
        "select distinct on (c.config_hash) c.version, a.active_context_version
           from app_contexts c join apps a on a.id = c.app_id
          where c.app_id = $1 and c.config_hash = $2
          order by c.config_hash, c.version desc",
    )
    .bind(id)
    .bind(&config_hash)
    .fetch_optional(&mut *tx)
    .await?;

    let (version, created) = match existing {
        Some((version, _)) => (version, false),
        None => {
            let version: i32 = sqlx::query_scalar(
                "select coalesce(max(version), 0) + 1 from app_contexts where app_id = $1",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "insert into app_contexts (app_id, version, config_hash, spec)
                 values ($1,$2,$3,$4)",
            )
            .bind(id)
            .bind(version)
            .bind(&config_hash)
            .bind(&body.spec)
            .execute(&mut *tx)
            .await?;
            (version, true)
        }
    };

    let activate = body.activate.unwrap_or(true);
    if activate {
        sqlx::query("update apps set active_context_version = $2 where id = $1")
            .bind(id)
            .bind(version)
            .execute(&mut *tx)
            .await?;
    }

    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "admin",
        if created {
            "app.context_uploaded"
        } else {
            "app.context_reused"
        },
        "app_context",
        json!({
            "version": version,
            "config_hash": config_hash,
            "prefix_hash": prefix.hash,
            "active": activate,
        }),
    )
    .await
    .ok();

    tx.commit().await?;

    Ok(Json(json!({
        "version": version,
        "created": created,
        "active": activate,
        "config_hash": config_hash,
        "app_prefix_hash": prefix.hash,
        "prefix_tokens_est": prefix.tokens_est,
        "tools_inline": prefix.tools.len(),
        "tools_declared": context.tools.len(),
        "legacy": false,
    })))
}

#[derive(Deserialize)]
pub struct ActivateContext {
    pub version: i32,
}

pub async fn activate_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ActivateContext>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let tenant = Tenant::app(id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let spec: Option<Value> =
        sqlx::query_scalar("select spec from app_contexts where app_id = $1 and version = $2")
            .bind(id)
            .bind(body.version)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(spec) = spec else {
        return Err(AppError::NotFound(format!(
            "context version {} does not exist for this app",
            body.version
        )));
    };
    sqlx::query("update apps set active_context_version = $2 where id = $1")
        .bind(id)
        .bind(body.version)
        .execute(&mut *tx)
        .await?;
    let context = crate::prompt::context_from_spec(&spec, body.version, "");
    let prefix = crate::prompt::app_prefix(&context).map_err(AppError::BadRequest)?;
    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "admin",
        "app.context_activated",
        "app_context",
        json!({ "version": body.version, "prefix_hash": prefix.hash }),
    )
    .await
    .ok();
    tx.commit().await?;
    Ok(Json(json!({
        "active_version": body.version,
        "app_prefix_hash": prefix.hash,
        "prefix_tokens_est": prefix.tokens_est,
    })))
}

pub async fn get_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    require_app_secret(&state, id, &headers).await?;
    let tenant = Tenant::app(id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let row: Option<(i32, String, Value, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select c.version, c.config_hash, c.spec, c.created_at
           from app_contexts c
           join apps a on a.id = c.app_id and a.active_context_version = c.version
          where c.app_id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let versions: Vec<i32> = sqlx::query_scalar(
        "select version from app_contexts where app_id = $1 order by version desc limit 20",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let Some((version, config_hash, spec, created_at)) = row else {
        return Ok(Json(json!({
            "active_version": null,
            "versions": versions,
            "note": "no uploaded context; the app runs on apps.config",
        })));
    };
    let prefix = crate::prompt::app_prefix(&crate::prompt::context_from_spec(
        &spec,
        version,
        &config_hash,
    ))
    .ok()
    .map(|p| json!({ "app_prefix_hash": p.hash, "prefix_tokens_est": p.tokens_est }));
    Ok(Json(json!({
        "active_version": version,
        "versions": versions,
        "config_hash": config_hash,
        "created_at": created_at,
        "spec": spec,
        "packed": prefix,
    })))
}

#[derive(Deserialize)]
pub struct PruneArtifactsRequest {
    /// Delete artifacts older than this many days (1..=3650).
    pub older_than_days: i64,
    /// Report what would be removed without deleting rows or blobs.
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /v1/admin/apps/{id}/prune-artifacts` — operator retention for media storage
/// (plans cap stored bytes; old generated files otherwise fill the quota forever).
/// Rows and their blobs go together; usage_records (billing history) stay intact.
pub async fn prune_artifacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PruneArtifactsRequest>,
) -> Result<Json<Value>, AppError> {
    require_bootstrap_admin(&state.cfg, &headers)?;
    if !(1..=3650).contains(&body.older_than_days) {
        return Err(AppError::BadRequest(
            "older_than_days must be between 1 and 3650".into(),
        ));
    }
    let exists: Option<Uuid> = sqlx::query_scalar("select id from apps where id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    if exists.is_none() {
        return Err(AppError::NotFound("app not found".into()));
    }
    let mut tx = crate::db::begin(&state.pool, &Tenant::app(id)).await?;
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "select id, storage_key, size from artifacts
          where app_id = $1 and created_at < now() - make_interval(days => $2)
          order by created_at asc",
    )
    .bind(id)
    .bind(body.older_than_days as i32)
    .fetch_all(&mut *tx)
    .await?;
    let bytes: i64 = rows.iter().map(|row| row.2).sum();
    if body.dry_run {
        tx.commit().await?;
        return Ok(Json(json!({
            "dry_run": true,
            "app_id": id,
            "older_than_days": body.older_than_days,
            "artifacts": rows.len(),
            "bytes": bytes,
        })));
    }
    let ids: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
    sqlx::query("delete from artifacts where app_id = $1 and id = any($2)")
        .bind(id)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut blobs_deleted = 0usize;
    let mut blob_errors = 0usize;
    for (artifact_id, key, _) in &rows {
        match state.blobs.delete(key).await {
            Ok(()) => blobs_deleted += 1,
            Err(err) => {
                blob_errors += 1;
                tracing::warn!(app = %id, artifact = %artifact_id, key = %key, error = %err, "prune blob delete failed");
            }
        }
    }
    tracing::warn!(app = %id, artifacts = rows.len(), bytes, blobs_deleted, blob_errors, "artifacts pruned");
    Ok(Json(json!({
        "pruned": rows.len(),
        "bytes": bytes,
        "blobs_deleted": blobs_deleted,
        "blob_errors": blob_errors,
    })))
}
