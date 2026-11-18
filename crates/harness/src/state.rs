use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::blobs::BlobStore;
use crate::config::Config;
use crate::providers::llm::Llm;
use crate::providers::media::Media;
use sqlx::PgPool;

type EpochCache = Arc<Mutex<HashMap<uuid::Uuid, (i32, Instant)>>>;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub pool: PgPool,
    pub llm: Arc<dyn Llm>,
    pub media: Arc<dyn Media>,
    pub blobs: Arc<dyn BlobStore>,
    /// app_id -> (session_epoch, fetched_at). Rotation takes effect within TTL.
    pub epochs: EpochCache,
}

impl AppState {
    pub fn tenant_for_user(&self, app_id: uuid::Uuid, user_id: uuid::Uuid) -> crate::db::Tenant {
        crate::db::Tenant::user(app_id, user_id)
    }

    /// Cached session epoch. Revocation latency after key rotation is the TTL.
    pub async fn session_epoch(&self, app_id: uuid::Uuid) -> Option<i32> {
        const TTL: Duration = Duration::from_secs(10);
        {
            let cache = self.epochs.lock().await;
            if let Some((epoch, at)) = cache.get(&app_id) {
                if at.elapsed() < TTL {
                    return Some(*epoch);
                }
            }
        }
        let epoch: Option<i32> = sqlx::query_scalar("select session_epoch from apps where id = $1")
            .bind(app_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten();
        if let Some(value) = epoch {
            self.epochs
                .lock()
                .await
                .insert(app_id, (value, Instant::now()));
        }
        epoch
    }

    pub async fn bump_session_epoch(&self, app_id: uuid::Uuid, new_epoch: i32) {
        self.epochs
            .lock()
            .await
            .insert(app_id, (new_epoch, Instant::now()));
    }
}
