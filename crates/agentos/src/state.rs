use std::sync::Arc;

use crate::blobs::BlobStore;
use crate::config::Config;
use crate::providers::llm::Llm;
use crate::providers::media::Media;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub pool: PgPool,
    pub llm: Arc<dyn Llm>,
    pub media: Arc<dyn Media>,
    pub blobs: Arc<dyn BlobStore>,
}

impl AppState {
    pub fn tenant_for_user(&self, app_id: uuid::Uuid, user_id: uuid::Uuid) -> crate::db::Tenant {
        crate::db::Tenant::user(app_id, user_id)
    }
}
