use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    /// `dev` (default) or `production`. Production refuses dev defaults.
    pub env_name: String,
    /// Password to set on the non-superuser `harness_app` role at migrate time.
    /// The migration creates it with a known development password; production must override it.
    pub app_db_password: Option<String>,
    pub database_url: String,
    pub bind_addr: String,
    pub public_base_url: String,
    pub jwt_secret: String,
    pub admin_key: String,
    pub artifact_signing_secret: String,
    pub worker_concurrency: usize,
    /// Edge rate limit per caller, requests/second (0 disables). A guard against a
    /// leaked publishable key driving provider spend, not a per-app quota.
    pub rate_limit_rps: u32,
    pub rate_limit_burst: u32,
    /// Master key for tenant provider keys (`app_secrets`). 32 bytes, base64 or hex.
    /// Empty means BYOK is unavailable — never "store it in the clear for now".
    pub master_key: String,
    /// Which generation of the master key this deployment uses; rows carry the version
    /// that wrapped them, so a rotation can be verified instead of assumed.
    pub master_key_version: i32,
    /// The previous generation, accepted for reading only while a rotation drains.
    pub master_key_previous: Option<String>,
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
    /// Second model tried once when the first fails before streaming (a 429, a 502).
    pub fallback_model: Option<String>,
    /// Consecutive failures that open the breaker; 0 disables it.
    pub breaker_failures: u32,
    pub breaker_cooldown_secs: u64,
}

#[derive(Clone, Debug)]
pub struct MediaConfig {
    pub provider: String, // mock | fal
    pub api_key: String,
    pub base_url: String,
    /// Text→image. `media.video_model` / `tts_model` / `stt_model` sit beside it because
    /// each modality is a different vendor model — a single id cannot serve four
    /// operations, and inventing defaults for the other three would 404 in production.
    /// Empty means "this deployment does not do that modality": callers fail closed with
    /// `media_unsupported` instead of calling a model that does not exist.
    pub model: String,
    pub video_model: String,
    /// video → text. Unlike the other ids this one has a real default, because it is the
    /// *route* that lets a chat run see a clip (`MEDIA.md` §5) and the documented model id
    /// is `fal-ai/video-understanding`. Set it to an empty string to declare that this
    /// deployment cannot understand video — then a video attachment is `media_unsupported`
    /// unless the app supplies frames.
    pub video_understanding_model: String,
    /// Declarative model bindings, as a JSON array (`MEDIA_BINDINGS`), merged over the
    /// built-in defaults by `capability`. Absent means "use the documented defaults".
    /// `providers::binding::ModelBinding` is the schema; the same shape can be supplied per
    /// app so a single deployment can route one app at a different model.
    pub bindings: Option<serde_json::Value>,
    pub tts_model: String,
    pub stt_model: String,
    /// How long a queue job may stay pending before the runtime gives up on it, in
    /// milliseconds. A video model measured at 280 s is normal for the vendors this
    /// runtime targets, so the ceiling is a deployment decision (`MEDIA_POLL_MAX_WAIT_MS`)
    /// and not a constant in the poll loop. Exceeding it is a provider error that names
    /// this key, so an operator knows exactly what to raise.
    pub poll_max_wait_ms: i64,
    pub price_micros_per_image: i64,
    /// The units are the ones providers bill in (MEDIA.md §8).
    pub price_micros_per_second: i64,
    /// Understanding is priced separately from generation: $0.01 per 5 s, i.e. 2,000 µ$/s.
    pub price_micros_per_second_understanding: i64,
    pub price_micros_per_minute: i64,
    pub price_micros_per_kchar: i64,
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
    /// The same bucket at a host a third party can reach, for presigned GET URLs handed to a
    /// model provider. Defaults to `endpoint` — set it when the store is only reachable
    /// inside the deployment's network.
    pub public_endpoint: Option<String>,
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
        let s3_public_endpoint = env::var("S3_PUBLIC_ENDPOINT")
            .ok()
            .filter(|v| !v.is_empty());
        Self {
            env_name: var("APP_ENV", "dev"),
            app_db_password: env::var("APP_DB_PASSWORD").ok().filter(|v| !v.is_empty()),
            database_url: var("DATABASE_URL", "postgres://localhost:5432/app_harness"),
            bind_addr: var("BIND_ADDR", "0.0.0.0:8080"),
            public_base_url: var("PUBLIC_BASE_URL", "http://localhost:8080"),
            jwt_secret: var("JWT_SECRET", "dev-only-jwt-secret-change-me"),
            admin_key: var("ADMIN_KEY", "agnt_admin_dev_key"),
            artifact_signing_secret: var("ARTIFACT_SIGNING_SECRET", "dev-only-artifact-secret"),
            worker_concurrency: var("WORKER_CONCURRENCY", "4").parse().unwrap_or(4),
            rate_limit_rps: var("RATE_LIMIT_RPS", "100").parse().unwrap_or(100),
            rate_limit_burst: var("RATE_LIMIT_BURST", "200").parse().unwrap_or(200),
            master_key: var("HARNESS_MASTER_KEY", ""),
            master_key_version: var("HARNESS_MASTER_KEY_VERSION", "1").parse().unwrap_or(1),
            master_key_previous: match var("HARNESS_MASTER_KEY_PREVIOUS", "") {
                v if v.trim().is_empty() => None,
                v => Some(v),
            },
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
                fallback_model: match var("LLM_FALLBACK_MODEL", "") {
                    v if v.trim().is_empty() => None,
                    v => Some(v),
                },
                breaker_failures: var("LLM_BREAKER_FAILURES", "5").parse().unwrap_or(5),
                breaker_cooldown_secs: var("LLM_BREAKER_COOLDOWN_SECS", "30").parse().unwrap_or(30),
            },
            media: MediaConfig {
                provider: media_provider,
                api_key: var("FAL_KEY", ""),
                base_url: var("FAL_BASE_URL", "https://queue.fal.run"),
                model: var("FAL_MODEL", "fal-ai/flux/schnell"),
                video_model: var("FAL_VIDEO_MODEL", ""),
                video_understanding_model: var(
                    "FAL_VIDEO_UNDERSTANDING_MODEL",
                    "fal-ai/video-understanding",
                ),
                bindings: env::var("MEDIA_BINDINGS")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .and_then(|v| serde_json::from_str(&v).ok()),
                tts_model: var("FAL_TTS_MODEL", ""),
                stt_model: var("FAL_STT_MODEL", ""),
                // Ten minutes: long enough for a queue-only video model, short enough that a
                // stuck job frees its worker the same hour it got stuck.
                poll_max_wait_ms: var("MEDIA_POLL_MAX_WAIT_MS", "600000")
                    .parse()
                    .unwrap_or(600_000),
                price_micros_per_image: var("FAL_PRICE_MICROS_PER_IMAGE", "3000")
                    .parse()
                    .unwrap_or(3_000),
                price_micros_per_second: var("FAL_PRICE_MICROS_PER_SECOND", "40000")
                    .parse()
                    .unwrap_or(40_000),
                price_micros_per_second_understanding: var(
                    "FAL_PRICE_MICROS_PER_SECOND_UNDERSTANDING",
                    "2000",
                )
                .parse()
                .unwrap_or(2_000),
                price_micros_per_minute: var("FAL_PRICE_MICROS_PER_MINUTE", "6000")
                    .parse()
                    .unwrap_or(6_000),
                price_micros_per_kchar: var("FAL_PRICE_MICROS_PER_KCHAR", "15000")
                    .parse()
                    .unwrap_or(15_000),
            },
            s3: S3Config {
                endpoint: s3_endpoint,
                public_endpoint: s3_public_endpoint,
                bucket: var("S3_BUCKET", "app-harness-artifacts"),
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
            data_dir: var("HARNESS_DATA_DIR", "./.data"),
        }
    }

    pub fn llm_is_live(&self) -> bool {
        self.llm.provider == "openrouter" && !self.llm.api_key.is_empty()
    }

    pub fn media_is_live(&self) -> bool {
        self.media.provider == "fal" && !self.media.api_key.is_empty()
    }
}

/// A fixed configuration for unit tests: no environment, no keys, no network. Prices
/// are the example prices in `MEDIA.md` §8 so cost assertions read as arithmetic.
#[cfg(test)]
pub fn test_config() -> Config {
    Config {
        env_name: "dev".into(),
        app_db_password: None,
        database_url: "postgres://localhost/app_harness".into(),
        bind_addr: "127.0.0.1:0".into(),
        public_base_url: "http://localhost:8080".into(),
        jwt_secret: "test".into(),
        admin_key: "test".into(),
        artifact_signing_secret: "test".into(),
        worker_concurrency: 1,
        rate_limit_rps: 10_000,
        rate_limit_burst: 10_000,
        master_key: String::new(),
        master_key_version: 1,
        master_key_previous: None,
        lease_seconds: 20,
        allow_chaos: false,
        worker_id: "test-worker".into(),
        llm: LlmConfig {
            provider: "mock".into(),
            api_key: String::new(),
            base_url: "http://localhost:1".into(),
            default_model: "mock".into(),
            cheap_model: "mock".into(),
            price_in_micros_per_mtok: 250_000,
            price_out_micros_per_mtok: 1_250_000,
            fallback_model: None,
            breaker_failures: 5,
            breaker_cooldown_secs: 30,
        },
        media: MediaConfig {
            provider: "mock".into(),
            api_key: String::new(),
            base_url: "http://localhost:1".into(),
            model: "fal-ai/flux/schnell".into(),
            video_model: String::new(),
            video_understanding_model: "fal-ai/video-understanding".into(),
            bindings: None,
            tts_model: String::new(),
            stt_model: String::new(),
            poll_max_wait_ms: 600_000,
            price_micros_per_image: 3_000,
            price_micros_per_second: 40_000,
            price_micros_per_second_understanding: 2_000,
            price_micros_per_minute: 6_000,
            price_micros_per_kchar: 15_000,
        },
        s3: S3Config {
            endpoint: None,
            public_endpoint: None,
            bucket: "test".into(),
            access_key: "test".into(),
            secret_key: "test".into(),
            region: "us-east-1".into(),
        },
        signal_webhook: None,
        run_webhook: None,
        llm_cache: "exact".into(),
        push: PushConfig {
            provider: "log".into(),
            expo_url: "http://localhost:1".into(),
        },
        data_dir: "./.data".into(),
    }
}
