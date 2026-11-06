use axum::extract::State;
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::db::Tenant;
use crate::signals;
use crate::state::AppState;
use crate::AppError;

#[derive(Deserialize)]
pub struct ClientEvent {
    pub name: String,
    #[serde(default)]
    pub dedup_key: Option<String>,
    #[serde(default)]
    pub payload: Value,
    /// The app's own timestamp. Server receive time is always recorded separately.
    #[serde(default)]
    pub event_time: Option<i64>,
}

/// Client-side conversion ingest. Dedup is per app, so a client SDK fire plus the
/// server's own observation of the same milestone counts once.
pub async fn ingest(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<ClientEvent>,
) -> Result<Json<Value>, AppError> {
    if body.name.trim().is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }
    let tenant = Tenant::user(user.app_id, user.user_id);
    let dedup = body.dedup_key.clone().unwrap_or_else(|| {
        format!(
            "client:{}:{}:{}",
            body.name,
            user.user_id,
            Utc::now().format("%Y-%m-%d")
        )
    });
    let payload = json!({
        "client_payload": body.payload,
        "event_time": body.event_time.unwrap_or_else(|| Utc::now().timestamp()),
        "received_at": Utc::now().timestamp(),
    });
    let inserted = signals::insert_event(
        &state.pool,
        &tenant,
        None,
        &body.name,
        &dedup,
        payload,
        "client",
    )
    .await?;

    crate::db::ledger_append(
        &state.pool,
        &tenant,
        None,
        "sdk",
        "signal.received",
        "conversion_event",
        json!({ "name": body.name, "dedup_key": dedup, "duplicate": !inserted }),
    )
    .await
    .ok();

    Ok(Json(json!({
        "ok": true,
        "deduplicated": !inserted,
        "dedup_key": dedup,
    })))
}
