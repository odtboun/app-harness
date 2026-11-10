use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    /// `dev` (default) or `production`. Production refuses dev defaults.
    pub env_name: String,
    /// Password to set on the non-superuser `agentos_app` role at migrate time.
    /// The migration creates it with a known development password; production must override it.
    pub app_db_password: Option<String>,
    pub database_url: String,
    pub bind_addr: String,
    pub public_base_url: String,
    pub jwt_secret: String,
    pub admin_key: String,
    pub artifact_signing_secret: String,
    pub worker_concurrency: usize,
    pub lease_seconds: i64,
    /// Dev-only: lets a run request a simulated provider failure so retry/backoff
    /// and terminal-failure paths can be tested end to end. Off by default.
    pub allow_chaos: bool,
    pub worker_id: String,
    pub llm: LlmConfig,
    pub media: MediaConfig,
    pub s3: S3Config,
    pub signal_webhook: Option<String>,
    /// Fallback destination for `run.completed` webhooks when an app has no
    /// `webhooks.run_completed` in its config.
    pub run_webhook: Option<String>,
    /// exact | off — exact caches deterministic responses per app (per-user unless
    /// the app opts into app scope).
    pub llm_cache: String,
    pub push: PushConfig,
    pub data_dir: String,
}

#[derive(Clone, Debug)]
pub struct LlmConfig {
    pub provider: String, // mock | openrouter
    pub api_key: String,
    pub base_url: String,
    pub default_model: String,
    pub cheap_model: String,
    pub price_in_micros_per_mtok: i64,
    pub price_out_micros_per_mtok: i64,
}

#[derive(Clone, Debug)]
pub struct MediaConfig {
    pub provider: String, // mock | fal
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub price_micros_per_image: i64,
}

#[derive(Clone, Debug)]
pub struct PushConfig {
    /// `log` (default, no third party) or `expo` (Expo Push Service, free, no certs)
    pub provider: String,
    pub expo_url: String,
}

#[derive(Clone, Debug)]
pub struct S3Config {
    pub endpoint: Option<String>,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}

fn var(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    pub fn from_env() -> Self {
        let llm_provider = var("LLM_PROVIDER", "mock");
        let media_provider = var("MEDIA_PROVIDER", "mock");
        let s3_endpoint = env::var("S3_ENDPOINT").ok().filter(|v| !v.is_empty());
        Self {
            env_name: var("APP_ENV", "dev"),
            app_db_password: env::var("APP_DB_PASSWORD").ok().filter(|v| !v.is_empty()),
            database_url: var("DATABASE_URL", "postgres://localhost:5432/agentos"),
            bind_addr: var("BIND_ADDR", "0.0.0.0:8080"),
            public_base_url: var("PUBLIC_BASE_URL", "http://localhost:8080"),
            jwt_secret: var("JWT_SECRET", "dev-only-jwt-secret-change-me"),
            admin_key: var("ADMIN_KEY", "agnt_admin_dev_key"),
            artifact_signing_secret: var("ARTIFACT_SIGNING_SECRET", "dev-only-artifact-secret"),
            worker_concurrency: var("WORKER_CONCURRENCY", "4").parse().unwrap_or(4),
            lease_seconds: var("LEASE_SECONDS", "20").parse().unwrap_or(20),
            allow_chaos: matches!(
                var("ALLOW_CHAOS", "false").to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            worker_id: var("WORKER_ID", &format!("worker-{}", std::process::id())),
            llm: LlmConfig {
                provider: llm_provider,
                api_key: var("OPENROUTER_API_KEY", ""),
                base_url: var("OPENROUTER_BASE_URL", "https://openrouter.ai/api/v1"),
                default_model: var("LLM_MODEL", "anthropic/claude-3.5-haiku"),
                cheap_model: var("LLM_CHEAP_MODEL", "meta-llama/llama-3.1-8b-instruct"),
                price_in_micros_per_mtok: var("LLM_PRICE_IN_MICROS_PER_MTOK", "250000")
                    .parse()
                    .unwrap_or(250_000),
                price_out_micros_per_mtok: var("LLM_PRICE_OUT_MICROS_PER_MTOK", "1250000")
                    .parse()
                    .unwrap_or(1_250_000),
            },
            media: MediaConfig {
                provider: media_provider,
                api_key: var("FAL_KEY", ""),
                base_url: var("FAL_BASE_URL", "https://queue.fal.run"),
                model: var("FAL_MODEL", "fal-ai/flux/schnell"),
                price_micros_per_image: var("FAL_PRICE_MICROS_PER_IMAGE", "3000")
                    .parse()
                    .unwrap_or(3_000),
            },
            s3: S3Config {
                endpoint: s3_endpoint,
                bucket: var("S3_BUCKET", "agentos-artifacts"),
                access_key: var("S3_ACCESS_KEY", "minioadmin"),
                secret_key: var("S3_SECRET_KEY", "minioadmin"),
                region: var("S3_REGION", "us-east-1"),
            },
            signal_webhook: env::var("SIGNAL_WEBHOOK_URL")
                .ok()
                .filter(|v| !v.is_empty()),
            run_webhook: env::var("RUN_WEBHOOK_URL").ok().filter(|v| !v.is_empty()),
            llm_cache: var("LLM_CACHE", "exact"),
            push: PushConfig {
                provider: var("PUSH_PROVIDER", "log"),
                expo_url: var("EXPO_PUSH_URL", "https://exp.host/--/api/v2/push/send"),
            },
            data_dir: var("AGENTOS_DATA_DIR", "./.data"),
        }
    }

    pub fn llm_is_live(&self) -> bool {
        self.llm.provider == "openrouter" && !self.llm.api_key.is_empty()
    }

    pub fn media_is_live(&self) -> bool {
        self.media.provider == "fal" && !self.media.api_key.is_empty()
    }
}
