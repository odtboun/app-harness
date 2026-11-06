//! Push delivery.
//!
//! The sandbox default is `log`: notifications land in the app inbox (the source of
//! truth) and nothing leaves the machine. `expo` posts to the Expo Push Service,
//! which fans out to APNs/FCM — no certificates, no Apple developer account, free.
//! Moving to direct APNs/FCM later is an adapter swap behind `deliver()`.

use serde_json::{json, Value};

use crate::config::Config;
use crate::db::{self, Tenant};
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct PushMessage {
    pub title: String,
    pub body: String,
    pub data: Value,
}

/// Returns how many device tokens were targeted (0 when the user has no device or
/// when the provider is `log`).
pub async fn deliver(cfg: &Config, pool: &PgPool, tenant: &Tenant, msg: &PushMessage) -> usize {
    let tokens = match device_tokens(pool, tenant).await {
        Ok(tokens) => tokens,
        Err(err) => {
            tracing::warn!(error = %err, "push: could not load device tokens");
            return 0;
        }
    };
    if tokens.is_empty() {
        return 0;
    }

    if cfg.push.provider != "expo" {
        tracing::info!(
            devices = tokens.len(),
            title = %msg.title,
            "push skipped (PUSH_PROVIDER=log)"
        );
        return 0;
    }

    let expo_tokens: Vec<&String> = tokens
        .iter()
        .filter(|t| t.starts_with("ExponentPushToken[") || t.starts_with("ExpoPushToken["))
        .collect();
    if expo_tokens.is_empty() {
        tracing::info!("push: no Expo tokens registered");
        return 0;
    }

    let payload: Vec<Value> = expo_tokens
        .iter()
        .map(|to| {
            json!({
                "to": to,
                "title": msg.title,
                "body": msg.body,
                "sound": "default",
                "data": msg.data,
            })
        })
        .collect();

    match reqwest::Client::new()
        .post(&cfg.push.expo_url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            tracing::info!(devices = expo_tokens.len(), title = %msg.title, "push sent (expo)");
        }
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            tracing::warn!(%status, body = %body, "push: expo rejected the request");
        }
        Err(err) => tracing::warn!(error = %err, "push: expo request failed"),
    }
    expo_tokens.len()
}

async fn device_tokens(pool: &PgPool, tenant: &Tenant) -> Result<Vec<String>, crate::AppError> {
    // scoped read: `devices` is tenant data and is protected by RLS
    let mut tx = db::begin(pool, tenant).await?;
    let tokens: Vec<String> =
        sqlx::query_scalar("select token from devices where app_id = $1 and user_id = $2")
            .bind(tenant.app_id)
            .bind(tenant.user_id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(tokens)
}
