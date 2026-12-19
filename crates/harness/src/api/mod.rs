use axum::routing::{get, post};
use axum::Router;
use serde_json::json;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::state::AppState;

pub mod admin;
pub mod artifacts;
pub mod attachments;
pub mod events;
pub mod ledger;
pub mod limits;
pub mod memory;
pub mod models;
pub mod notifications;
pub mod openai;
pub mod runs;
pub mod schedules;
pub mod session;
pub mod ui;
pub mod usage;

pub fn router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers(Any);

    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/harness/version", get(version))
        .route("/v1/session", post(session::create))
        // Uploads are JSON base64 (no multipart feature), so the body limit has to be
        // raised for this route only: 20 MB of bytes is ~27 MB of base64.
        .route(
            "/v1/attachments",
            post(attachments::create).layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/v1/runs", post(runs::create).get(runs::list))
        .route("/v1/runs/{id}", get(runs::get_one))
        .route("/v1/runs/{id}/events", get(runs::events))
        // OpenAI-shaped entry point: a client changes its base URL, nothing else
        .route("/v1/chat/completions", post(openai::chat_completions))
        // The operator's view: same binary, server-rendered, cookie from the admin key
        .route("/admin/ui", get(ui::apps))
        .route(
            "/admin/ui/login",
            get(ui::login_page).post(ui::login_submit),
        )
        .route("/admin/ui/apps/{id}", get(ui::app))
        .route("/admin/ui/apps/{id}/runs/{run_id}", get(ui::run))
        .route("/v1/runs/{id}/approve", post(runs::approve))
        .route("/v1/runs/{id}/cancel", post(runs::cancel))
        .route(
            "/v1/runs/{id}/tools/{call_id}/result",
            post(runs::submit_tool_result),
        )
        .route(
            "/v1/schedules",
            get(schedules::list).post(schedules::create),
        )
        .route(
            "/v1/schedules/{id}",
            axum::routing::delete(schedules::remove),
        )
        .route(
            "/v1/artifacts/{id}",
            get(artifacts::get_one).delete(artifacts::delete_one),
        )
        // The generic model surface (MODEL_BINDINGS.md §5): what this deployment can do,
        // and a durable run of one capability.
        .route("/v1/models", get(models::list))
        .route("/v1/models/{capability}", post(models::invoke))
        .route("/v1/memory", get(memory::list).post(memory::upsert))
        .route("/v1/memory/{key}", axum::routing::delete(memory::remove))
        .route("/v1/ledger", get(ledger::list))
        .route("/v1/usage", get(usage::summary))
        .route("/v1/events", post(events::ingest))
        .route("/v1/notifications", get(notifications::list))
        .route("/v1/notifications/{id}/read", post(notifications::read))
        .route("/v1/devices", post(notifications::register_device))
        .route(
            "/v1/admin/apps",
            post(admin::create_app).get(admin::list_apps),
        )
        .route(
            "/v1/admin/apps/{id}",
            get(admin::get_app)
                .patch(admin::patch_app)
                .delete(admin::delete_app),
        )
        .route("/v1/admin/apps/{id}/rotate-keys", post(admin::rotate_keys))
        .route("/v1/admin/apps/{id}/disable", post(admin::disable_app))
        .route("/v1/admin/apps/{id}/enable", post(admin::enable_app))
        .route(
            "/v1/admin/apps/{id}/prune-artifacts",
            post(admin::prune_artifacts),
        )
        .route("/v1/admin/apps/{id}/secrets", get(admin::list_secrets))
        .route(
            "/v1/admin/apps/{id}/secrets/{name}",
            axum::routing::put(admin::put_secret).delete(admin::delete_secret),
        )
        .route(
            "/v1/admin/apps/{id}/secrets/{name}/verify",
            post(admin::verify_secret),
        )
        .route(
            "/v1/admin/apps/{id}/context",
            get(admin::get_context).post(admin::put_context),
        )
        .route(
            "/v1/admin/apps/{id}/context/activate",
            post(admin::activate_context),
        )
        .route("/v1/admin/apps/{id}/overview", get(admin::overview))
        .route("/v1/admin/apps/{id}/signals", get(admin::signals))
        .route("/v1/admin/apps/{id}/runs", get(admin::runs))
        .route("/v1/admin/apps/{id}/ledger", get(admin::ledger))
        .route(
            "/v1/admin/apps/{id}/runs/{run_id}/replay",
            post(admin::replay_run),
        )
        .route(
            "/v1/admin/apps/{id}/runs/{run_id}/events",
            get(admin::run_events),
        )
        // Bodies are buffered before a handler sees them; 2 MB is every route except
        // /v1/attachments, which sets its own 32 MB ceiling.
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        // Outermost, so a flood is rejected before auth touches the database.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            limits::limit,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state)
}

/// Build the shared runtime state (pool, providers, blob store).
pub async fn bootstrap(cfg: Config) -> anyhow::Result<AppState> {
    let pool = crate::db::connect(&cfg.database_url).await?;
    // One resilient backend per provider preset; the router picks the preset the app's
    // `config.llm.provider` names. Each preset keeps its own fallback model and breaker.
    let breaker = || crate::providers::resilience::BreakerConfig {
        failures: cfg.llm.breaker_failures,
        cooldown: std::time::Duration::from_secs(cfg.llm.breaker_cooldown_secs),
    };
    let llm: std::sync::Arc<dyn crate::providers::llm::Llm> = if cfg.llm_provider_live() {
        let mut routes: Vec<(String, std::sync::Arc<dyn crate::providers::llm::Llm>)> =
            Vec::with_capacity(cfg.llm.presets.len());
        for preset in &cfg.llm.presets {
            let primary: std::sync::Arc<dyn crate::providers::llm::Llm> = std::sync::Arc::new(
                crate::providers::llm::OpenRouter::from_preset(cfg.clone(), preset),
            );
            // The fallback is the same provider on a different model: a slug-level
            // failover is the common case (one model rate-limited, its neighbour not).
            let fallback = preset.fallback_model.as_ref().map(|_| primary.clone());
            let routed: std::sync::Arc<dyn crate::providers::llm::Llm> =
                std::sync::Arc::new(crate::providers::resilience::ResilientLlm::new(
                    primary,
                    fallback,
                    preset.fallback_model.clone(),
                    breaker(),
                ));
            routes.push((preset.name.clone(), routed));
        }
        std::sync::Arc::new(crate::providers::llm::LlmRouter::new(
            &cfg.llm.provider,
            routes,
        ))
    } else {
        let primary: std::sync::Arc<dyn crate::providers::llm::Llm> =
            std::sync::Arc::new(crate::providers::llm::MockLlm::new(cfg.clone()));
        std::sync::Arc::new(crate::providers::resilience::ResilientLlm::new(
            primary,
            None,
            cfg.llm.fallback_model.clone(),
            breaker(),
        ))
    };
    let media: std::sync::Arc<dyn crate::providers::media::Media> = if cfg.media_provider_live() {
        std::sync::Arc::new(crate::providers::media::Fal::new(cfg.clone()))
    } else {
        std::sync::Arc::new(crate::providers::media::MockMedia::new(cfg.clone()))
    };
    let blobs = crate::blobs::build(&cfg).await;
    Ok(AppState {
        cfg: std::sync::Arc::new(cfg),
        pool,
        llm,
        media,
        blobs,
        epochs: Default::default(),
    })
}

async fn version() -> axum::Json<serde_json::Value> {
    axum::Json(json!({
        "name": "app-harness",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn health(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<serde_json::Value> {
    let db_ok: bool = sqlx::query_scalar("select 1")
        .fetch_one(&state.pool)
        .await
        .map(|v: i32| v == 1)
        .unwrap_or(false);
    axum::Json(json!({
        "ok": db_ok,
        "db": db_ok,
        "llm_provider": state.llm.provider_name(),
        "llm_providers": state
            .cfg
            .llm
            .presets
            .iter()
            .filter(|p| state.cfg.llm_provider_live() && p.name != "mock")
            .map(|p| p.name.clone())
            .collect::<Vec<_>>(),
        "media_provider": state.media.provider_name(),
        "blob_backend": state.blobs.backend(),
        "live_llm": state.cfg.llm_provider_live() || state.cfg.llm_is_live(),
        "live_media": state.cfg.media_provider_live() || state.cfg.media_is_live(),
        "signal_sink": state.cfg.signal_webhook.is_some(),
    }))
}
