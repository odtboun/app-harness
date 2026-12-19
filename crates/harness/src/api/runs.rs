use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::engine::worker::enqueue_signal;
use crate::state::AppState;
use crate::AppError;

const WORKFLOWS: [&str; 5] = [
    "chat",
    "agent",
    "studio_job",
    "subscription_audit",
    "model_call",
];

/// Task shapes from the harness (T1–T9). Recorded so cost and latency can be
/// attributed per workload later; nothing branches on them yet.
const SHAPES: [&str; 8] = [
    "extract", "media", "converse", "plan", "research", "transact", "ui", "batch",
];

#[derive(Deserialize)]
pub struct CreateRun {
    pub workflow: String,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub client_context: Value,
    /// Do not start before this instant. The row is created now (so the client has a
    /// run id) and the claim query skips it until it is due.
    #[serde(default)]
    pub schedule_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Optional workload shape (docs/SDK_HARNESS_CONTRACT.md §2.3).
    #[serde(default)]
    pub shape: Option<String>,
    /// Playbooks from the app context, appended to the tail for this run only.
    #[serde(default)]
    pub playbooks: Vec<String>,
    /// Per-run money and step ceiling. The harness calls this budget-first.
    #[serde(default)]
    pub budget: Value,
    /// Attachment artifact ids (MEDIA.md §2). Resolved tenant-scoped; an unknown or
    /// foreign id is a 404, never a silently empty list.
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    /// Synthesise the reply as audio (MEDIA.md, contract §2.6).
    #[serde(default)]
    pub voice: bool,
}

/// Which modalities a workflow can actually use, given the app's config. Checked at
/// creation so an unsupported modality fails **before** the run is queued (§10.3) —
/// a queued run that fails on its first step has already cost a lease and a retry.
fn check_media_support(
    workflow: &str,
    attachments: &[crate::attachment::Attachment],
    app_cfg: &Value,
    video_understanding: bool,
) -> Result<(), AppError> {
    // Two routes for a clip, in this order (MEDIA.md §5): the media provider's video
    // understanding (journaled, per second), or frames the caller already extracted —
    // `media.frame_extractor` declares that the clip was turned into image attachments.
    // Nothing is transcoded here, so with neither route the run never starts.
    let frame_extractor = app_cfg
        .pointer("/media/frame_extractor")
        .map(|v| !v.is_null() && v != &json!(false))
        .unwrap_or(false);
    for attachment in attachments {
        let supported = match (workflow, attachment.modality.as_str()) {
            ("chat", "image") | ("chat", "audio") => true,
            ("chat", "video") => video_understanding || frame_extractor,
            ("studio_job", "image") => true,
            ("studio_job", _) => false,
            // `model_call` accepts a modality only if the capability it names does, and
            // that check needs the capability — see `model_call::check_request` below.
            ("model_call", _) => true,
            _ => false,
        };
        if !supported {
            return Err(AppError::media_unsupported(
                match (workflow, attachment.modality.as_str()) {
                    ("chat", "video") => format!(
                        "workflow 'chat' cannot use video attachment {}: no video understanding \
                     model is configured (media.video_understanding_model / \
                     FAL_VIDEO_UNDERSTANDING_MODEL, e.g. fal-ai/video-understanding) and the app \
                     has no media.frame_extractor",
                        attachment.id
                    ),
                    _ => format!(
                        "workflow '{workflow}' does not accept {} attachments",
                        attachment.modality
                    ),
                },
            ));
        }
    }
    Ok(())
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateRun>,
) -> Result<Json<Value>, AppError> {
    if !WORKFLOWS.contains(&body.workflow.as_str()) {
        return Err(AppError::BadRequest(format!(
            "unknown workflow '{}' (expected one of {:?})",
            body.workflow, WORKFLOWS
        )));
    }
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut input = if body.input.is_null() {
        json!({})
    } else {
        body.input.clone()
    };
    input["client_context"] = body.client_context.clone();

    if let Some(shape) = &body.shape {
        if !SHAPES.contains(&shape.as_str()) {
            return Err(AppError::BadRequest(format!(
                "unknown shape '{shape}' (expected one of {SHAPES:?})"
            )));
        }
        input["shape"] = json!(shape);
    }
    if !body.playbooks.is_empty() {
        input["playbooks"] = json!(body.playbooks);
    }
    if !body.budget.is_null() {
        input["budget"] = body.budget.clone();
    }

    // entitlements: inspect but do not let a client widen them
    let app_row: Option<(Value, i32)> =
        sqlx::query_as("select config, config_version from apps where id = $1")
            .bind(user.app_id)
            .fetch_optional(&state.pool)
            .await?;
    let (app_cfg, config_version) = app_row.unwrap_or_else(|| (json!({}), 1));

    // BYOK pre-flight for the workflows that call a text provider: refuse before a run is
    // queued when the app has no key and the deployment has none either.
    if matches!(
        body.workflow.as_str(),
        "chat" | "agent" | "studio_job" | "subscription_audit"
    ) {
        let (preset, key) =
            crate::workflows::resolve_text_key(&state.pool, &state.cfg, &tenant, &app_cfg).await?;
        crate::workflows::ensure_llm_key(&state.cfg, tenant.app_id, preset, &key)?;
    }

    // ── media: resolve, ownership-check, and fail closed before queueing ─────
    // `attachment::resolve` runs inside a scoped transaction and asks for exactly the
    // ids the client named: an unknown or foreign id is a 404 rather than an empty list
    // (the RLS trap in reverse, AGENTS.md rule 4).
    let attachments = crate::attachment::resolve(
        &state.pool,
        &tenant,
        &state.cfg,
        state.blobs.as_ref(),
        &body.attachments,
        &["attachment"],
    )
    .await?;
    crate::attachment::check_run_limits(&attachments)?;
    check_media_support(
        &body.workflow,
        &attachments,
        &app_cfg,
        state.media.capabilities().video_understanding,
    )?;
    // BYOK pre-flight for media: refuse before queueing when this run will need the media
    // provider and no Fal key exists (neither the app's nor the deployment's).
    let audio_is_native = app_cfg
        .pointer("/media/audio_input")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_video = attachments.iter().any(|a| a.is_video());
    let has_audio = attachments.iter().any(|a| a.is_audio());
    let needs_media = body.workflow == "studio_job"
        || (body.workflow == "chat"
            && (body.voice || has_video || (has_audio && !audio_is_native)))
        || (body.workflow == "model_call"
            && input
                .get("capability")
                .and_then(|v| v.as_str())
                .map(|c| c != "chat")
                .unwrap_or(false));
    if needs_media {
        let key = crate::byok::fal_api_key(&state.pool, &state.cfg, &tenant).await?;
        crate::workflows::ensure_media_key(&state.cfg, tenant.app_id, &key)?;
    }
    // `model_call` through this route still has to name a capability the deployment runs,
    // with an attachment its modality accepts — a typed 4xx, not a run that dies at step 1.
    if body.workflow == "model_call" {
        let capability = input
            .get("capability")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                AppError::BadRequest("workflow 'model_call' needs input.capability".into())
            })?;
        let prompt = input.get("input").and_then(|v| v.as_str());
        crate::workflows::model_call::check_request(capability, prompt, &attachments)?;
    }
    // `studio_job` takes an optional reference attachment: a still for img2img /
    // image-to-video, a clip for video-to-video with `kind: "video"`. Validated here for
    // the same reason the attachments are: a queued run that dies on its first step is a
    // worse error message and a wasted lease.
    if body.workflow == "studio_job" {
        if let Some(reference) = input.get("reference").and_then(|v| v.as_str()) {
            let id = Uuid::parse_str(reference)
                .map_err(|_| AppError::media_invalid("input.reference must be an artifact id"))?;
            let resolved = crate::attachment::resolve(
                &state.pool,
                &tenant,
                &state.cfg,
                state.blobs.as_ref(),
                &[id],
                &["attachment", "image", "video"],
            )
            .await?;
            let reference = resolved
                .into_iter()
                .next()
                .ok_or_else(|| AppError::NotFound(format!("attachment not found: {id}")))?;
            let kind = input
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("image");
            if reference.is_video() && kind != "video" {
                return Err(AppError::media_invalid(format!(
                    "reference {id} is a video; a video reference needs \"kind\": \"video\" \
                     (video-to-video), and kind '{kind}' has no clip equivalent"
                )));
            }
            if !reference.is_image() && !reference.is_video() {
                return Err(AppError::media_invalid(format!(
                    "reference {id} is {}, and a studio reference must be an image or a video",
                    reference.modality
                )));
            }
        }
    }
    if body.voice && !state.media.capabilities().speech {
        return Err(AppError::media_unsupported(format!(
            "voice replies need speech synthesis and provider '{}' cannot synthesise",
            state.media.provider_name()
        )));
    }
    if !attachments.is_empty() {
        // The resolved attachments ride in the run input as metadata only — no signed
        // url, no bytes (MEDIA.md §10.2) — so the workflow can see them without a second
        // ownership check and a replay sees exactly what the original attempt saw.
        let mut stored = attachments.clone();
        for attachment in &mut stored {
            attachment.url = None;
            attachment.data = None;
        }
        input["attachments"] = serde_json::to_value(&stored).unwrap_or_else(|_| json!([]));
    }
    if body.voice {
        input["voice"] = json!(true);
    }

    enforce_quota(&state, &tenant, &app_cfg).await?;

    // The app prefix is shared by every user of the app, so it is known at creation
    // — it does not depend on the user or the request. Apps that have never uploaded
    // a context have no row here; their workflow records the prefix when it packs.
    let prefix = crate::prompt::active_prefix(&state.pool, &tenant).await;
    let (context_version, app_prefix_hash, prefix_tokens_est) = match &prefix {
        Some((version, packed)) => (
            Some(*version),
            Some(packed.hash.clone()),
            Some(packed.tokens_est),
        ),
        None => (None, None, None),
    };

    // The run keeps the version and a snapshot of the config that produced it, so
    // "which prompt/model/guardrails ran this" is answerable after the config changes.
    let scheduled_for = body.schedule_at;
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let inserted: Option<(Uuid, String)> = sqlx::query_as(
        "insert into runs (app_id, user_id, workflow, input, idempotency_key,
                           wake_at, config_version, config_snapshot,
                           context_version, app_prefix_hash, prefix_tokens_est)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
         on conflict (app_id, user_id, idempotency_key) where idempotency_key is not null
         do nothing
         returning id, status",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&body.workflow)
    .bind(&input)
    .bind(&body.idempotency_key)
    .bind(scheduled_for)
    .bind(config_version)
    .bind(&app_cfg)
    .bind(context_version)
    .bind(app_prefix_hash.clone())
    .bind(prefix_tokens_est)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    let (run_id, status) = match inserted {
        Some(row) => row,
        None => {
            // idempotent replay: return the run that already exists (scoped read)
            let mut tx = db::begin(&state.pool, &tenant).await?;
            let existing: Option<(Uuid, String)> = sqlx::query_as(
                "select id, status from runs
                 where app_id=$1 and user_id=$2 and idempotency_key=$3",
            )
            .bind(user.app_id)
            .bind(user.user_id)
            .bind(&body.idempotency_key)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            existing.ok_or_else(|| AppError::Conflict("idempotency key already used".into()))?
        }
    };

    db::ledger_append(
        &state.pool,
        &tenant,
        Some(run_id),
        "sdk",
        "run.created",
        "run",
        json!({ "workflow": body.workflow }),
    )
    .await
    .ok();

    let future = scheduled_for
        .map(|when| when > chrono::Utc::now())
        .unwrap_or(false);
    let _ = db::emit_event(
        &state.pool,
        &tenant,
        run_id,
        if future {
            "run.scheduled"
        } else {
            "run.queued"
        },
        json!({ "workflow": body.workflow, "scheduled_for": scheduled_for }),
    )
    .await;

    Ok(Json(json!({
        "run_id": run_id,
        "status": status,
        "workflow": body.workflow,
        "config_version": config_version,
        "context_version": context_version,
        "app_prefix_hash": app_prefix_hash,
        "prefix_tokens_est": prefix_tokens_est,
        "scheduled_for": scheduled_for,
        "attachments": attachments.iter().map(|a| a.id).collect::<Vec<_>>(),
        "voice": body.voice,
        "stream_url": format!("{}/v1/runs/{}/events", state.cfg.public_base_url, run_id),
    })))
}

/// Shared with `POST /v1/models/{capability}`: an invoke is a run, so it is subject to the
/// same monthly-credit and daily-run ceilings as any other run.
pub(crate) async fn enforce_quota(
    state: &AppState,
    tenant: &Tenant,
    app_cfg: &Value,
) -> Result<(), AppError> {
    let monthly_limit = app_cfg
        .pointer("/limits/monthly_credits_micros")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let daily_limit = app_cfg
        .pointer("/limits/runs_per_day_per_user")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    // Per-app request rate, before anything is queued: a partner's integration hammering the
    // deployment is one address and many users, so the bucket is keyed by app.
    let rps = app_cfg
        .pointer("/limits/rps")
        .and_then(|v| v.as_u64())
        .unwrap_or(20) as u32;
    if !crate::api::limits::allow_app(tenant.app_id, rps) {
        return Err(AppError::RateLimited(format!(
            "rate_limited: this app may make {rps} requests/second"
        )));
    }

    // An app-level daily cap, separate from the per-user one: it bounds what one partner can
    // spend on the box in a day even if every one of their users stays under their own cap.
    let app_daily_limit = app_cfg
        .pointer("/limits/runs_per_day")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if app_daily_limit > 0 {
        let app_scope = Tenant::app(tenant.app_id);
        let mut tx = db::begin(&state.pool, &app_scope).await?;
        let count: i64 = sqlx::query_scalar(
            "select count(*) from runs where app_id = $1 and created_at >= date_trunc('day', now())",
        )
        .bind(tenant.app_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if count >= app_daily_limit {
            return Err(AppError::QuotaExceeded(format!(
                "quota_exceeded: this app has used its {app_daily_limit} runs for today"
            )));
        }
    }

    // Runs-per-month is a plan allowance (the hosted plans sell a fixed number of runs a
    // month), separate from spend: counted from the runs table so it needs no usage row.
    let monthly_runs_limit = app_cfg
        .pointer("/limits/runs_per_month")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if monthly_runs_limit > 0 {
        let app_scope = Tenant::app(tenant.app_id);
        let mut tx = db::begin(&state.pool, &app_scope).await?;
        let count: i64 = sqlx::query_scalar(
            "select count(*) from runs where app_id = $1 and created_at >= date_trunc('month', now())",
        )
        .bind(tenant.app_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if count >= monthly_runs_limit {
            let _ = crate::signals::insert_event(
                &state.pool,
                tenant,
                None,
                "quota_exceeded",
                &format!("quota:month-runs:{}", tenant.app_id),
                json!({ "limit": monthly_runs_limit, "used": count, "window": "month" }),
                "server",
            )
            .await;
            return Err(AppError::MonthlyRunsExceeded(format!(
                "monthly limit of {monthly_runs_limit} runs reached"
            )));
        }
    }

    if daily_limit > 0 {
        let mut tx = db::begin(&state.pool, tenant).await?;
        let count: i64 = sqlx::query_scalar(
            "select count(*) from runs where user_id = $1 and created_at >= date_trunc('day', now())",
        )
        .bind(tenant.require_user_id()?)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if count >= daily_limit {
            let _ = crate::signals::insert_event(
                &state.pool,
                tenant,
                None,
                "quota_exceeded",
                &format!(
                    "quota:day:{}:{}",
                    tenant.app_id,
                    tenant.user_id.unwrap_or_default()
                ),
                json!({ "limit": daily_limit, "window": "day" }),
                "server",
            )
            .await;
            return Err(AppError::QuotaExceeded(format!(
                "daily limit of {daily_limit} runs reached"
            )));
        }
    }

    if monthly_limit > 0 {
        let mut tx = db::begin(&state.pool, &Tenant::app(tenant.app_id)).await?;
        let spent: i64 = sqlx::query_scalar(
            "select coalesce(sum(cost_micros),0)::bigint from usage_records
             where app_id = $1 and created_at >= date_trunc('month', now())",
        )
        .bind(tenant.app_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if spent >= monthly_limit {
            let _ = crate::signals::insert_event(
                &state.pool,
                tenant,
                None,
                "quota_exceeded",
                &format!("quota:month:{}", tenant.app_id),
                json!({ "limit": monthly_limit, "spent": spent, "window": "month" }),
                "server",
            )
            .await;
            return Err(AppError::QuotaExceeded(
                "app credit limit reached for this period".into(),
            ));
        }
    }
    Ok(())
}

pub async fn list(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object(
            'id', id, 'workflow', workflow, 'status', status, 'created_at', created_at,
            'finished_at', finished_at, 'cost_micros', cost_micros,
            'summary', coalesce(output->>'text', output->>'summary', '')
         ) from runs where app_id=$1 and user_id=$2 order by created_at desc limit 50",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "runs": rows })))
}

pub async fn get_one(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let run: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(r) - 'lease_owner' - 'lease_expires_at' from runs r
         where id = $1 and app_id = $2 and user_id = $3",
    )
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(run) = run else {
        return Err(AppError::NotFound("run not found".into()));
    };

    let steps: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('name', name, 'status', status, 'attempt', attempt,
            'started_at', started_at, 'finished_at', finished_at, 'error', error)
         from run_steps where run_id = $1 order by seq",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let approvals: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'step', step, 'status', status,
            'payload', payload, 'created_at', created_at)
         from approvals where run_id = $1 order by created_at desc",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let artifacts: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'kind', kind, 'content_type', content_type,
            'size', size, 'meta', meta, 'created_at', created_at)
         from artifacts where run_id = $1 order by created_at",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // irreversible actions actually applied by this run (exactly-once ledger)
    let side_effects: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('kind', kind, 'status', status,
            'idempotency_key', idempotency_key, 'result', result, 'created_at', created_at)
         from side_effects where run_id = $1 order by created_at",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // Media is priced in the unit the provider bills in (`image`, `second`, `minute`,
    // `kchar`), so the run has to show those rows and not only a token count.
    let usage: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('kind', kind, 'unit', unit, 'quantity', quantity,
            'cost_micros', cost_micros)
         from usage_records where run_id = $1 order by id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let tool_calls: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('call_id', call_id, 'tool', tool, 'args', args,
            'mode', mode, 'executor', executor, 'status', status, 'result', result,
            'error', error, 'round', round, 'idx', idx, 'idempotency_key', idempotency_key,
            'created_at', created_at, 'finished_at', finished_at)
         from tool_calls where run_id = $1 order by round, idx",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(json!({
        "run": run,
        "steps": steps,
        "approvals": approvals,
        "artifacts": artifacts,
        "side_effects": side_effects,
        "usage": usage,
        "tool_calls": tool_calls,
    })))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    pub after: Option<i32>,
    pub follow: Option<i32>,
}

struct StreamState {
    state: AppState,
    tenant: Tenant,
    run_id: Uuid,
    cursor: i32,
    follow: bool,
    finished: bool,
    deadline: chrono::DateTime<chrono::Utc>,
}

pub async fn events(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let status: String = {
        let mut tx = db::begin(&state.pool, &tenant).await?;
        let found: Option<String> = sqlx::query_scalar(
            "select status from runs where id = $1 and app_id = $2 and user_id = $3",
        )
        .bind(id)
        .bind(user.app_id)
        .bind(user.user_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        found.ok_or_else(|| AppError::NotFound("run not found".into()))?
    };

    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i32>().ok());
    let cursor = q.after.or(last_event_id).unwrap_or(0);
    let follow = q.follow.unwrap_or(1) == 1 && !is_terminal(&status);

    let st = StreamState {
        state,
        tenant,
        run_id: id,
        cursor,
        follow,
        finished: false,
        deadline: chrono::Utc::now() + chrono::Duration::minutes(30),
    };

    let stream = futures_util::stream::unfold(st, |mut st| async move {
        loop {
            if st.finished || chrono::Utc::now() > st.deadline {
                return None;
            }
            let fetched = fetch_events(&st).await;
            match fetched {
                Ok((rows, terminal)) => {
                    if !rows.is_empty() {
                        st.cursor = rows.last().map(|(seq, _, _)| *seq).unwrap_or(st.cursor);
                        let events: Vec<Result<Event, Infallible>> = rows
                            .into_iter()
                            .map(|(seq, ty, data)| {
                                Ok(Event::default()
                                    .id(seq.to_string())
                                    .event(ty)
                                    .data(data.to_string()))
                            })
                            .collect();
                        return Some((futures_util::stream::iter(events), st));
                    }
                    if terminal || !st.follow {
                        st.finished = true;
                        let end = Ok(Event::default()
                            .event("stream.end")
                            .data(json!({ "run_id": st.run_id }).to_string()));
                        return Some((futures_util::stream::iter(vec![end]), st));
                    }
                    tokio::time::sleep(Duration::from_millis(55)).await;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(400)).await,
            }
        }
    })
    .flatten();

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "canceled")
}

/// The journal read behind both SSE surfaces: the app's own `/v1/runs/{id}/events` and
/// the OpenAI shim's translator. One query, one ordering, so the two cannot disagree.
pub async fn poll_events(
    pool: &sqlx::PgPool,
    tenant: &Tenant,
    run_id: Uuid,
    after: i32,
) -> Result<(Vec<(i32, String, Value)>, bool), AppError> {
    let mut tx = db::begin(pool, tenant).await?;
    let rows: Vec<(i32, String, Value)> = sqlx::query_as(
        "select seq, type, data from run_events
         where run_id = $1 and seq > $2 order by seq limit 200",
    )
    .bind(run_id)
    .bind(after)
    .fetch_all(&mut *tx)
    .await?;
    let status: String = sqlx::query_scalar("select status from runs where id = $1")
        .bind(run_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((rows, is_terminal(&status)))
}

async fn fetch_events(st: &StreamState) -> Result<(Vec<(i32, String, Value)>, bool), AppError> {
    let mut tx = db::begin(&st.state.pool, &st.tenant).await?;
    let rows: Vec<(i32, String, Value)> = sqlx::query_as(
        "select seq, type, data from run_events
         where run_id = $1 and seq > $2 order by seq limit 200",
    )
    .bind(st.run_id)
    .bind(st.cursor)
    .fetch_all(&mut *tx)
    .await?;
    let status: String = sqlx::query_scalar("select status from runs where id = $1")
        .bind(st.run_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((rows, is_terminal(&status)))
}

#[derive(Deserialize)]
pub struct ApprovalRequest {
    pub approval_id: Uuid,
    pub decision: String,
    #[serde(default)]
    pub note: Option<String>,
}

pub async fn approve(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<ApprovalRequest>,
) -> Result<Json<Value>, AppError> {
    if body.decision != "approve" && body.decision != "reject" {
        return Err(AppError::BadRequest(
            "decision must be 'approve' or 'reject'".into(),
        ));
    }
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "select step, status from approvals
         where id = $1 and run_id = $2 and app_id = $3 and user_id = $4",
    )
    .bind(body.approval_id)
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (step, status) = row.ok_or_else(|| AppError::NotFound("approval not found".into()))?;
    if status != "pending" {
        return Err(AppError::Conflict(format!("approval already {status}")));
    }
    // the run must actually be parked on this gate; a canceled/finished run is final
    let run_status: String = sqlx::query_scalar(
        "select status from runs where id = $1 and app_id = $2 and user_id = $3",
    )
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if run_status != "waiting" {
        return Err(AppError::Conflict(format!(
            "run is {run_status}, not waiting for approval"
        )));
    }
    sqlx::query(
        "update approvals set status = $2, decided_at = now(), decided_by = $3, note = $4
         where id = $1",
    )
    .bind(body.approval_id)
    .bind(if body.decision == "approve" {
        "approved"
    } else {
        "rejected"
    })
    .bind(&user.external_id)
    .bind(&body.note)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    enqueue_signal(
        &state,
        &tenant,
        id,
        &format!("approval:{step}"),
        json!({ "decision": body.decision, "note": body.note }),
    )
    .await?;

    db::ledger_append(
        &state.pool,
        &tenant,
        Some(id),
        "user",
        "approval.decided",
        "approval",
        json!({ "approval_id": body.approval_id, "step": step, "decision": body.decision }),
    )
    .await?;

    let _ = db::emit_event(
        &state.pool,
        &tenant,
        id,
        "approval.decided",
        json!({ "approval_id": body.approval_id, "decision": body.decision }),
    )
    .await;

    Ok(Json(
        json!({ "ok": true, "run_id": id, "decision": body.decision }),
    ))
}

#[derive(Deserialize)]
pub struct ToolResultRequest {
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Phase 4: a client-executed tool posts its result here. The tool row is the
/// journal; a duplicate submission returns the recorded success, a submission for
/// a finished/canceled call is a conflict, and the worker is woken by a signal.
pub async fn submit_tool_result(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, call_id)): Path<(Uuid, String)>,
    Json(body): Json<ToolResultRequest>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let error_text = body.error.filter(|e| !e.trim().is_empty());
    if error_text.is_none() && body.result.as_ref().is_none_or(|v| v.is_null()) {
        return Err(AppError::BadRequest(
            "provide result (non-null) or error".into(),
        ));
    }
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let row: Option<(String, i32, String)> = sqlx::query_as(
        "select status, max_result_bytes, tool from tool_calls
          where run_id = $1 and call_id = $2 and app_id = $3 and user_id = $4",
    )
    .bind(id)
    .bind(&call_id)
    .bind(user.app_id)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, max_bytes, tool)) = row else {
        tx.commit().await?;
        return Err(AppError::NotFound(format!(
            "tool call not found: {call_id}"
        )));
    };
    if status == "completed" {
        tx.commit().await?;
        return Ok(Json(
            json!({ "ok": true, "duplicate": true, "call_id": call_id }),
        ));
    }
    if !matches!(status.as_str(), "waiting" | "pending") {
        tx.commit().await?;
        return Err(AppError::Conflict(format!("tool call is already {status}")));
    }
    if let Some(result) = &body.result {
        let size = serde_json::to_vec(result).map(|v| v.len()).unwrap_or(0);
        if size > max_bytes as usize {
            tx.commit().await?;
            return Err(AppError::BadRequest(format!(
                "tool result is {size} bytes, over the tool's {max_bytes}-byte cap"
            )));
        }
    }
    let new_status = if error_text.is_some() {
        "failed"
    } else {
        "completed"
    };
    sqlx::query(
        "update tool_calls
            set status = $3, result = coalesce($4, result), error = coalesce($5, error),
                finished_at = now(), updated_at = now()
          where run_id = $1 and call_id = $2 and status in ('waiting','pending')",
    )
    .bind(id)
    .bind(&call_id)
    .bind(new_status)
    .bind(&body.result)
    .bind(&error_text)
    .execute(&mut *tx)
    .await?;
    let event = if new_status == "completed" {
        json!({ "call_id": call_id, "tool": tool, "result": body.result })
    } else {
        json!({ "call_id": call_id, "tool": tool, "error": error_text })
    };
    let event_type = if new_status == "completed" {
        "tool.completed"
    } else {
        "tool.failed"
    };
    db::emit_event_in(&mut tx, &tenant, id, event_type, event).await?;
    tx.commit().await?;

    enqueue_signal(
        &state,
        &tenant,
        id,
        &format!("tool:{call_id}"),
        json!({ "call_id": call_id }),
    )
    .await?;
    db::ledger_append(
        &state.pool,
        &tenant,
        Some(id),
        "user",
        "tool.result_submitted",
        "tool",
        json!({ "call_id": call_id, "status": new_status }),
    )
    .await
    .ok();
    Ok(Json(json!({
        "ok": true,
        "run_id": id,
        "call_id": call_id,
        "status": new_status,
    })))
}

pub async fn cancel(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    let updated = sqlx::query(
        "update runs set status='canceled', finished_at=now(), updated_at=now()
         where id=$1 and app_id=$2 and user_id=$3 and status in ('queued','running','waiting')",
    )
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated > 0 {
        sqlx::query(
            "update tool_calls set status='expired', error='run canceled', finished_at=now(),
                    updated_at=now()
              where run_id=$1 and app_id=$2 and user_id=$3 and status in ('pending','waiting')",
        )
        .bind(id)
        .bind(user.app_id)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if updated == 0 {
        return Err(AppError::Conflict("run is not cancellable".into()));
    }
    let _ = db::emit_event(&state.pool, &tenant, id, "run.canceled", json!({})).await;
    db::ledger_append(
        &state.pool,
        &tenant,
        Some(id),
        "user",
        "run.canceled",
        "run",
        json!({}),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> crate::attachment::Attachment {
        crate::attachment::Attachment::new(Uuid::new_v4(), "video", "video/mp4")
    }

    /// A clip at creation time: accepted when *something* can see it, rejected with a
    /// message that names the knob otherwise (`MEDIA.md` §5, §10.3).
    #[test]
    fn chat_video_needs_understanding_or_frames_and_the_error_names_the_model() {
        let attachment = video();

        let err = check_media_support("chat", std::slice::from_ref(&attachment), &json!({}), false)
            .unwrap_err();
        assert_eq!(err.code(), "media_unsupported");
        let message = err.to_string();
        assert!(
            message.contains("FAL_VIDEO_UNDERSTANDING_MODEL"),
            "{message}"
        );
        assert!(
            message.contains("media.video_understanding_model"),
            "{message}"
        );

        // a media provider that understands clips is enough on its own…
        check_media_support("chat", std::slice::from_ref(&attachment), &json!({}), true).unwrap();
        // …and so is an app that has already turned the clip into frames.
        check_media_support(
            "chat",
            &[attachment],
            &json!({ "media": { "frame_extractor": "frames@v1" } }),
            false,
        )
        .unwrap();
    }

    #[test]
    fn studio_attachments_still_reject_video_and_other_workflows_reject_everything() {
        let err = check_media_support("studio_job", &[video()], &json!({}), true).unwrap_err();
        assert_eq!(err.code(), "media_unsupported");
        let err =
            check_media_support("subscription_audit", &[video()], &json!({}), true).unwrap_err();
        assert_eq!(err.code(), "media_unsupported");
    }
}
