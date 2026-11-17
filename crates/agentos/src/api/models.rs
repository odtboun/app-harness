//! `GET /v1/models` and `POST /v1/models/{capability}` — the generic model surface
//! (`leftspin-harness/docs/MODEL_BINDINGS.md` §5).
//!
//! Both routes read the *same* merged table: the deployment's bindings with the app's
//! `config.models` over them, by capability (§6). That is the whole point of the pair —
//! "what can this deployment do" and "what did this app just run" cannot disagree.
//!
//! Invoking is deliberately **not** a request/response shortcut: it creates a `model_call`
//! run, so the call is journaled, leased, replayable and metered like any other run. The
//! HTTP response is a 202 and a `stream_url`; the answer arrives on the run.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::providers::binding::ModelBinding;
use crate::state::AppState;
use crate::workflows::model_call;
use crate::AppError;

/// The table one app sees. The one implementation of "deployment defaults, app overrides".
pub fn app_bindings(state: &AppState, app_cfg: &Value) -> Vec<ModelBinding> {
    ModelBinding::for_app(state.media.model_bindings(), app_cfg)
}

/// `GET /v1/models`
///
/// `available: false` plus a `reason` is how a deployment stays up when one vendor's key is
/// missing: you can always ask what the deployment can do. The reason names the **env var**,
/// never its value — this route must never leak a credential.
pub async fn list(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, AppError> {
    let app_cfg = crate::workflows::app_config_for(&state.pool, user.app_id).await;
    let provider = state.media.provider_name();
    let models: Vec<Value> = app_bindings(&state, &app_cfg)
        .iter()
        .map(|binding| {
            let reason = binding.unavailable(&state.cfg);
            json!({
                "capability": binding.capability,
                "provider": binding.provider_or(provider),
                "model": binding.model,
                "transport": binding.transport,
                "unit": binding.unit,
                "price_micros_per_unit": binding.price_micros,
                "available": reason.is_none(),
                "reason": reason,
            })
        })
        .collect();
    Ok(Json(json!({ "models": models })))
}

#[derive(Deserialize)]
pub struct InvokeModel {
    /// The caller's text: the question for understanding, the prompt for generation, the
    /// text to speak. Absent for `stt`.
    #[serde(default)]
    pub input: Option<String>,
    /// Attachment artifact ids, resolved tenant-scoped — an unknown or foreign id is a
    /// `404`, never a silently empty list.
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    /// `{aspect?, detailed?, duration_sec?, voice?}` — capability-specific, and ignored
    /// when the binding does not declare that field (§2, §3).
    #[serde(default)]
    pub params: Value,
}

/// `POST /v1/models/{capability}` → `202 {run_id, status, stream_url}`.
///
/// Everything that can be rejected is rejected **here**, before a run exists: an unknown
/// capability, a binding that cannot run, a modality the capability does not take, an
/// attachment that is not the caller's. A queued run that dies on its first step is a worse
/// error message and a wasted lease.
pub async fn invoke(
    State(state): State<AppState>,
    user: AuthUser,
    Path(capability): Path<String>,
    Json(body): Json<InvokeModel>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let capability = capability.trim().to_ascii_lowercase();
    let app_cfg = crate::workflows::app_config_for(&state.pool, user.app_id).await;
    let table = app_bindings(&state, &app_cfg);
    let binding = table
        .iter()
        .find(|binding| binding.capability == capability)
        .cloned()
        .ok_or_else(|| {
            AppError::model_unsupported(format!(
                "capability '{capability}' is not available on this deployment; GET /v1/models \
                 lists {} configured",
                table.len()
            ))
        })?;
    if let Some(reason) = binding.unavailable(&state.cfg) {
        return Err(AppError::model_unsupported(format!(
            "capability '{capability}' is not available: {reason}"
        )));
    }

    let tenant = Tenant::user(user.app_id, user.user_id);
    let attachments = crate::attachment::resolve(
        &state.pool,
        &tenant,
        &state.cfg,
        state.blobs.as_ref(),
        &body.attachments,
        // An upload (`attachment`) or a previous generation can be fed back in — a media
        // result is input (MEDIA.md §6).
        &["attachment", "image", "video", "audio"],
    )
    .await?;
    crate::attachment::check_run_limits(&attachments)?;
    let prompt = body
        .input
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    model_call::check_request(&capability, prompt, &attachments)?;

    let mut input = json!({
        "capability": binding.capability,
        // Recorded on the run so "which model answered" is answerable from the journal,
        // even after the app's binding changes.
        "provider": binding.provider_or(state.media.provider_name()),
        "model": binding.model,
    });
    if let Some(prompt) = prompt {
        input["input"] = json!(prompt);
    }
    if !body.params.is_null() {
        input["params"] = body.params.clone();
    }
    if !attachments.is_empty() {
        // Metadata only: no signed url, no bytes (MEDIA.md §10.2). The step mints the url.
        let mut stored = attachments.clone();
        for attachment in &mut stored {
            attachment.url = None;
            attachment.data = None;
        }
        input["attachments"] = serde_json::to_value(&stored).unwrap_or_else(|_| json!([]));
    }

    crate::api::runs::enforce_quota(&state, &tenant, &app_cfg).await?;

    let prefix = crate::prompt::active_prefix(&state.pool, &tenant).await;
    let (context_version, app_prefix_hash, prefix_tokens_est) = match &prefix {
        Some((version, packed)) => (
            Some(*version),
            Some(packed.hash.clone()),
            Some(packed.tokens_est),
        ),
        None => (None, None, None),
    };
    let config_version: i32 = sqlx::query_scalar("select config_version from apps where id = $1")
        .bind(user.app_id)
        .fetch_optional(&state.pool)
        .await?
        .unwrap_or(1);

    let mut tx = db::begin(&state.pool, &tenant).await?;
    let run_id: Uuid = sqlx::query_scalar(
        "insert into runs (app_id, user_id, workflow, input, config_version, config_snapshot,
                           context_version, app_prefix_hash, prefix_tokens_est)
         values ($1,$2,'model_call',$3,$4,$5,$6,$7,$8) returning id",
    )
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&input)
    .bind(config_version)
    .bind(&app_cfg)
    .bind(context_version)
    .bind(app_prefix_hash)
    .bind(prefix_tokens_est)
    .fetch_one(&mut *tx)
    .await?;
    let status: String = sqlx::query_scalar("select status from runs where id = $1")
        .bind(run_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    db::ledger_append(
        &state.pool,
        &tenant,
        Some(run_id),
        "sdk",
        "run.created",
        "run",
        json!({ "workflow": "model_call", "capability": capability }),
    )
    .await
    .ok();
    let _ = db::emit_event(
        &state.pool,
        &tenant,
        run_id,
        "run.queued",
        json!({ "workflow": "model_call", "capability": capability }),
    )
    .await;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "run_id": run_id,
            "status": status,
            "capability": capability,
            "stream_url": format!("{}/v1/runs/{}/events", state.cfg.public_base_url, run_id),
        })),
    ))
}
