use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.trim().to_lowercase().as_bytes());
    hex::encode(hasher.finalize())
}

/// In-app notification inbox (source of truth) + push adapter seam.
pub async fn notify_user(
    pool: &sqlx::PgPool,
    tenant: &Tenant,
    run_id: Option<Uuid>,
    title: &str,
    body: &str,
    data: Value,
) {
    let Ok(mut tx) = db::begin(pool, tenant).await else {
        return;
    };
    let inserted: Result<Uuid, _> = sqlx::query_scalar(
        "insert into notifications (app_id, user_id, run_id, title, body, data)
         values ($1,$2,$3,$4,$5,$6) returning id",
    )
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(run_id)
    .bind(title)
    .bind(body)
    .bind(&data)
    .fetch_one(&mut *tx)
    .await;
    if let Ok(id) = inserted {
        let _ = tx.commit().await;
        if let Some(run_id) = run_id {
            let _ = db::emit_event(
                pool,
                tenant,
                run_id,
                "notification.created",
                json!({ "notification_id": id, "title": title, "body": body }),
            )
            .await;
        }
        // Push adapter: APNs/FCM is a v1 delivery detail. The device also receives
        // these over SSE and in the inbox, so the sandbox needs no certificates.
        let tokens: Vec<String> =
            sqlx::query_scalar("select token from devices where app_id = $1 and user_id = $2")
                .bind(tenant.app_id)
                .bind(tenant.user_id)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        tracing::info!(devices = tokens.len(), title, "push notification queued");
    }
}

pub async fn insert_event(
    pool: &sqlx::PgPool,
    tenant: &Tenant,
    run_id: Option<Uuid>,
    name: &str,
    dedup_key: &str,
    payload: Value,
    source: &str,
) -> Result<bool, AppError> {
    let mut tx = db::begin(pool, tenant).await?;
    let inserted = sqlx::query(
        "insert into conversion_events (app_id, user_id, run_id, name, dedup_key, payload, source)
         values ($1,$2,$3,$4,$5,$6,$7)
         on conflict (app_id, dedup_key) do nothing",
    )
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(run_id)
    .bind(name)
    .bind(dedup_key)
    .bind(&payload)
    .bind(source)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    Ok(inserted)
}

/// Server-side conversion events: emitted because the runtime actually observed
/// the milestone. Dedup keys make a replay (or a client SDK double-fire) a no-op.
pub async fn on_run_completed(
    state: &AppState,
    tenant: &Tenant,
    run_id: Uuid,
    workflow: &str,
    output: &Value,
) {
    let user_id = match tenant.user_id {
        Some(u) => u,
        None => return,
    };
    let slug: Option<String> = sqlx::query_scalar("select slug from apps where id = $1")
        .bind(tenant.app_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    let app_slug = slug.unwrap_or_else(|| "unknown".into());

    let base = json!({
        "workflow": workflow,
        "app": app_slug,
        "published": output.get("published").cloned().unwrap_or(json!(null)),
    });

    let _ = insert_event(
        &state.pool,
        tenant,
        Some(run_id),
        "run_completed",
        &format!("run:{run_id}"),
        base.clone(),
        "server",
    )
    .await;

    let _ = insert_event(
        &state.pool,
        tenant,
        Some(run_id),
        "first_run_completed",
        &format!("first_run:{user_id}"),
        base.clone(),
        "server",
    )
    .await;

    if workflow == "studio_job" && output.get("published").and_then(|v| v.as_bool()) == Some(true) {
        let _ = insert_event(
            &state.pool,
            tenant,
            Some(run_id),
            "first_render_published",
            &format!("first_render:{user_id}"),
            base,
            "server",
        )
        .await;
    }
}

/// Outbox delivery loop: drains `conversion_events` to the configured destination.
pub async fn delivery_loop(state: AppState) {
    let Some(webhook) = state.cfg.signal_webhook.clone() else {
        tracing::info!("no SIGNAL_WEBHOOK_URL set — conversion events stay queued in the outbox");
        return;
    };
    let client = reqwest::Client::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let rows: Vec<(Uuid, Uuid, Uuid, String, String, Value, i32)> = match sqlx::query_as(
            "select id, app_id, user_id, name, dedup_key, payload, attempts
             from claim_conversion_events(20)",
        )
        .fetch_all(&state.pool)
        .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "signal claim failed");
                continue;
            }
        };

        for (id, app_id, user_id, name, dedup_key, payload, attempts) in rows {
            let external: Option<String> = {
                let tenant = Tenant::app(app_id);
                match db::begin(&state.pool, &tenant).await {
                    Ok(mut tx) => {
                        let row = sqlx::query_scalar("select external_id from users where id = $1")
                            .bind(user_id)
                            .fetch_optional(&mut *tx)
                            .await
                            .ok()
                            .flatten();
                        let _ = tx.commit().await;
                        row
                    }
                    Err(_) => None,
                }
            };
            let body = json!({
                "pixel_id": app_id,
                "events": [{
                    "event_name": name,
                    "event_id": dedup_key,
                    "event_time": Utc::now().timestamp(),
                    "action_source": "app",
                    "user_data": {
                        "external_id": [sha256_hex(&external.unwrap_or_else(|| user_id.to_string()))]
                    },
                    "custom_data": payload,
                }]
            });
            let tenant = Tenant::app(app_id);
            let result = client
                .post(&webhook)
                .header("x-agentos-event-id", &dedup_key)
                .json(&body)
                .send()
                .await;
            let ok = result
                .as_ref()
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            let mut tx = match db::begin(&state.pool, &tenant).await {
                Ok(tx) => tx,
                Err(_) => continue,
            };
            if ok {
                let _ = sqlx::query(
                    "update conversion_events set status='delivered', delivered_at=now(), attempts=attempts+1
                     where id=$1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await;
            } else if attempts + 1 >= 5 {
                let _ = sqlx::query(
                    "update conversion_events set status='failed', attempts=attempts+1 where id=$1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await;
            } else {
                let backoff = 2i64.pow((attempts + 1).clamp(1, 4) as u32);
                let _ = sqlx::query(
                    "update conversion_events set status='pending', attempts=attempts+1,
                        next_attempt_at = now() + ($2 || ' seconds')::interval where id=$1",
                )
                .bind(id)
                .bind(backoff.to_string())
                .execute(&mut *tx)
                .await;
            }
            let _ = tx.commit().await;
            tracing::info!(event = %name, delivered = ok, "conversion event delivery");
        }
    }
}
