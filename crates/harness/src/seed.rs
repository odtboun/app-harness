use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{generate_key, hash_secret};

/// Matches `Config::key_prefixes` (seed is called before/without a full config in tests).
fn key_prefixes() -> (&'static str, &'static str) {
    match std::env::var("HARNESS_KEY_MODE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "live" | "production" => ("pk_live_", "sk_live_"),
        _ => ("pk_test_", "sk_test_"),
    }
}

pub struct SeededApp {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub publishable_key: String,
    pub secret_key: Option<String>,
}

fn luma_config() -> Value {
    json!({
        "plan": "studio-dev",
        "branding": { "primary": "#FF8A3D", "logo": "luma" },
        "models": { "default": "anthropic/claude-3.5-haiku" },
        "routing": { "cheap_sources": ["tiktok", "meta_ads"] },
        "limits": { "monthly_credits_micros": 5_000_000, "runs_per_day_per_user": 25 },
        "prompts": {
            "system": "You are Luma's studio agent. You plan and render still-image sets for social campaigns. Be decisive and brief."
        },
        "guardrails": { "blocked_terms": ["make a deepfake", "csam"] }
    })
}

fn nova_config() -> Value {
    json!({
        "plan": "chat-dev",
        "branding": { "primary": "#56D9FF", "logo": "nova" },
        "models": { "default": "anthropic/claude-3.5-haiku" },
        "routing": { "cheap_sources": ["tiktok"] },
        "limits": { "monthly_credits_micros": 3_000_000, "runs_per_day_per_user": 200 },
        "prompts": {
            "system": "You are Nova, a concise, warm assistant inside a mobile app. Use short paragraphs. Offer to continue work in the background when a task is long."
        },
        "guardrails": { "blocked_terms": ["make a deepfake", "csam"] }
    })
}

/// Idempotent: existing apps keep their keys; a missing key file triggers rotation
/// so the sandbox can always be wired up in one command.
pub async fn seed(pool: &PgPool, reset: bool) -> anyhow::Result<Vec<SeededApp>> {
    if reset {
        sqlx::query("delete from apps where slug in ('luma-studio','nova-chat')")
            .execute(pool)
            .await?;
    }

    let mut out = Vec::new();
    for (name, slug, config) in [
        ("Luma Studio", "luma-studio", luma_config()),
        ("Nova", "nova-chat", nova_config()),
    ] {
        let existing: Option<(Uuid, String)> =
            sqlx::query_as("select id, publishable_key from apps where slug = $1")
                .bind(slug)
                .fetch_optional(pool)
                .await?;

        if let Some((id, publishable_key)) = existing {
            let (_pk_prefix, sk_prefix) = key_prefixes();
            let secret = generate_key(sk_prefix);
            let prefix = secret.chars().take(12).collect::<String>();
            sqlx::query("update apps set secret_key_hash=$2, secret_key_prefix=$3 where id=$1")
                .bind(id)
                .bind(hash_secret(&secret))
                .bind(&prefix)
                .execute(pool)
                .await?;
            out.push(SeededApp {
                id,
                name: name.to_string(),
                slug: slug.to_string(),
                publishable_key,
                secret_key: Some(secret),
            });
            continue;
        }

        let (pk_prefix, sk_prefix) = key_prefixes();
        let publishable = generate_key(pk_prefix);
        let secret = generate_key(sk_prefix);
        let prefix = secret.chars().take(12).collect::<String>();
        let id: Uuid = sqlx::query_scalar(
            "insert into apps (name, slug, publishable_key, secret_key_hash, secret_key_prefix, config)
             values ($1,$2,$3,$4,$5,$6) returning id",
        )
        .bind(name)
        .bind(slug)
        .bind(&publishable)
        .bind(hash_secret(&secret))
        .bind(&prefix)
        .bind(&config)
        .fetch_one(pool)
        .await?;
        out.push(SeededApp {
            id,
            name: name.to_string(),
            slug: slug.to_string(),
            publishable_key: publishable,
            secret_key: Some(secret),
        });
    }
    Ok(out)
}
