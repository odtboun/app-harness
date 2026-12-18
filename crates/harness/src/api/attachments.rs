//! `POST /v1/attachments` — the only place bytes cross the wire.
//!
//! `MEDIA.md` §2: an attachment is an artifact row with `kind = 'attachment'` and
//! `run_id = null`, plus a blob. Axum here has no multipart feature, so the body is
//! JSON with base64 `data` — one deliberate, documented shape rather than two.
//!
//! Everything that can be rejected is rejected here, at the boundary: an unknown
//! modality, a mime outside the allowlist, a file over 20 MB. `MEDIA.md` §7 is explicit
//! that exceeding a limit is `media_too_large` at the boundary, never mid-run.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::attachment::{self, Attachment};
use crate::auth::AuthUser;
use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::workflows::{artifact_key, artifact_url};
use crate::AppError;

#[derive(Deserialize)]
pub struct CreateAttachment {
    /// base64 (a `data:` prefix is tolerated). Never a URL — the runtime owns storage.
    pub data: String,
    pub mime: String,
    pub modality: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Optional client-declared dimensions. Preferred over probing when present, because
    /// the caller usually knows and the runtime deliberately has no image/audio decoder
    /// beyond the two trivial header parsers in `attachment::probe`.
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateAttachment>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let modality = body.modality.trim().to_ascii_lowercase();
    let mime = body.mime.trim().to_ascii_lowercase();
    attachment::validate_mime(&modality, &mime)?;

    let encoded = body
        .data
        .split_once(";base64,")
        .map(|(_, rest)| rest)
        .unwrap_or(&body.data);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| AppError::media_invalid(format!("data is not valid base64: {e}")))?;
    if bytes.is_empty() {
        return Err(AppError::media_invalid("data is empty"));
    }
    attachment::check_size(bytes.len())?;
    crate::quota::ensure_storage(&state.pool, user.app_id, bytes.len() as i64).await?;

    let (probed_width, probed_height, probed_duration) =
        attachment::probe(&bytes, &modality, &mime);
    let id = Uuid::new_v4();
    let mut attachment = Attachment::new(id, &modality, &mime);
    attachment.name = body
        .name
        .clone()
        .map(|n| n.replace(['\r', '\n'], " ").trim().to_string())
        .filter(|n| !n.is_empty());
    attachment.bytes = Some(bytes.len() as i64);
    attachment.width = body.width.or(probed_width);
    attachment.height = body.height.or(probed_height);
    attachment.duration_ms = body.duration_ms.or(probed_duration);

    let key = artifact_key(user.app_id, Some(user.user_id), None, id, &mime);
    state
        .blobs
        .put(&key, bytes)
        .await
        .map_err(|e| AppError::Other(anyhow::anyhow!("blob put: {e}")))?;

    // `run_id` stays null: an upload is not part of a run yet (contract §2.6).
    let meta = json!({
        "modality": attachment.modality,
        "width": attachment.width,
        "height": attachment.height,
        "duration_ms": attachment.duration_ms,
        "name": attachment.name,
    });
    let tenant = Tenant::user(user.app_id, user.user_id);
    let mut tx = db::begin(&state.pool, &tenant).await?;
    sqlx::query(
        "insert into artifacts (id, app_id, user_id, run_id, kind, content_type, size, storage_key, meta)
         values ($1,$2,$3,null,'attachment',$4,$5,$6,$7)",
    )
    .bind(id)
    .bind(user.app_id)
    .bind(user.user_id)
    .bind(&mime)
    .bind(attachment.bytes)
    .bind(&key)
    .bind(&meta)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let url = artifact_url(&state.cfg, user.app_id, id);
    attachment.url = Some(url.clone());

    db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "sdk",
        "attachment.created",
        "artifact",
        json!({
            "artifact_id": id,
            "modality": attachment.modality,
            "mime": attachment.mime,
            "bytes": attachment.bytes,
        }),
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({ "attachment": attachment, "url": url })),
    ))
}
