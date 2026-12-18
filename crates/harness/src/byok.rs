//! The tenant provider-key store: `app_secrets`, envelope-encrypted.
//!
//! Each app can bring its own provider key. That is what makes ten partners on one
//! deployment possible without ten deployments — and it is why the key cannot live in the
//! environment: it is per tenant, it is decrypted per request, and it must survive a
//! database dump without being readable from it.
//!
//! Everything here runs inside a tenant-scoped transaction (RLS), reads and writes only
//! `app_secrets`, and treats the master key as a required dependency: if
//! `HARNESS_MASTER_KEY` is unset, `put` and `get` fail with an actionable message rather
//! than storing a key in the clear "temporarily".

use anyhow::{anyhow, bail, Context};
use sqlx::PgPool;
use uuid::Uuid;

use crate::crypto::{self, Sealed};
use crate::db::{self, Tenant};

/// What a caller may name a secret. Kept restrictive on purpose: this name is used in
/// SQL predicates and shown in the UI.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn require_master(cfg: &crate::config::Config) -> anyhow::Result<[u8; crypto::KEY_LEN]> {
    if cfg.master_key.trim().is_empty() {
        bail!(
            "HARNESS_MASTER_KEY is not set, so provider keys cannot be stored encrypted. \
             Generate one with `openssl rand -base64 32` and restart."
        );
    }
    crypto::parse_master_key(&cfg.master_key)
}

/// A sealed row, straight from `app_secrets`.
type SealedRow = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, i32);
/// A sealed row plus its name, for a rotation pass.
type NamedSealedRow = (String, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, i32);

/// Store or replace one secret. Returns the master-key version that wrapped it.
pub async fn put(
    pool: &PgPool,
    cfg: &crate::config::Config,
    tenant: &Tenant,
    name: &str,
    value: &str,
) -> anyhow::Result<i32> {
    if !valid_name(name) {
        bail!("secret name must be 1-64 chars of [a-z0-9_-]");
    }
    if value.trim().is_empty() {
        bail!("refusing to store an empty secret");
    }
    let master = require_master(cfg)?;
    let sealed = crypto::seal(&master, cfg.master_key_version, value.as_bytes())?;

    let mut tx = db::begin(pool, tenant).await?;
    sqlx::query(
        "insert into app_secrets (app_id, name, nonce, ciphertext, wrapped_key, wrap_nonce, key_version, legacy, updated_at)
         values ($1,$2,$3,$4,$5,$6,$7,false, now())
         on conflict (app_id, name) do update
            set nonce = excluded.nonce,
                ciphertext = excluded.ciphertext,
                wrapped_key = excluded.wrapped_key,
                wrap_nonce = excluded.wrap_nonce,
                key_version = excluded.key_version,
                legacy = false,
                updated_at = now()",
    )
    .bind(tenant.app_id)
    .bind(name)
    .bind(&sealed.nonce)
    .bind(&sealed.ciphertext)
    .bind(&sealed.wrapped_key)
    .bind(&sealed.wrap_nonce)
    .bind(sealed.key_version)
    .execute(&mut *tx)
    .await
    .context("storing the secret")?;
    tx.commit().await?;
    Ok(sealed.key_version)
}

/// One app-level provider key (`llm_api_key`, `fal_api_key`, …), for one request only.
///
/// `Ok(None)` means either the deployment has no master key (BYOK disabled, secrets
/// cannot be stored) or this app has not stored a key yet — never another tenant's key.
pub async fn api_key(
    pool: &PgPool,
    cfg: &crate::config::Config,
    tenant: &Tenant,
    name: &str,
) -> Result<Option<crate::providers::llm::SecretString>, crate::AppError> {
    if cfg.master_key.trim().is_empty() {
        return Ok(None);
    }
    let raw = get(pool, cfg, tenant, name)
        .await
        .map_err(|e| crate::AppError::Other(anyhow::anyhow!("app_secrets: {e}")))?;
    Ok(raw.map(crate::providers::llm::SecretString))
}

/// The app's own text-provider key (`llm_api_key`).
pub async fn llm_api_key(
    pool: &PgPool,
    cfg: &crate::config::Config,
    tenant: &Tenant,
) -> Result<Option<crate::providers::llm::SecretString>, crate::AppError> {
    api_key(pool, cfg, tenant, "llm_api_key").await
}

/// The app's own media-provider key (`fal_api_key`).
pub async fn fal_api_key(
    pool: &PgPool,
    cfg: &crate::config::Config,
    tenant: &Tenant,
) -> Result<Option<crate::providers::llm::SecretString>, crate::AppError> {
    api_key(pool, cfg, tenant, "fal_api_key").await
}

/// Read one secret for use. `None` means the app has not set it; an unopenable row is an
/// error, not a fallback to a deployment key — silently using the wrong credential is how
/// one tenant gets billed for another.
pub async fn get(
    pool: &PgPool,
    cfg: &crate::config::Config,
    tenant: &Tenant,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let master = require_master(cfg)?;
    let mut tx = db::begin(pool, tenant).await?;
    let row: Option<SealedRow> = sqlx::query_as(
        "select nonce, ciphertext, coalesce(wrapped_key, '\\x'::bytea),
                coalesce(wrap_nonce, '\\x'::bytea), key_version
           from app_secrets where app_id = $1 and name = $2",
    )
    .bind(tenant.app_id)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await
    .context("reading the secret")?;
    tx.commit().await?;

    let Some((nonce, ciphertext, wrapped_key, wrap_nonce, key_version)) = row else {
        return Ok(None);
    };
    if key_version != cfg.master_key_version {
        // Rotation is a deliberate operation: unwrapping with the previous key is fine,
        // but the operator must know the row is stale, so the error names both versions.
        if let Some(previous) = cfg.master_key_previous.as_deref() {
            let previous = crypto::parse_master_key(previous)
                .context("HARNESS_MASTER_KEY_PREVIOUS is not a valid master key")?;
            if key_version == cfg.master_key_version - 1 {
                let value = crypto::open(
                    &previous,
                    &Sealed {
                        nonce,
                        ciphertext,
                        wrapped_key,
                        wrap_nonce,
                        key_version,
                    },
                )?;
                return Ok(Some(
                    String::from_utf8(value).context("secret is not utf-8")?,
                ));
            }
        }
        bail!(
            "secret '{name}' was wrapped with master key v{key_version} but this deployment runs v{}: \
             rewrap it (`harness secrets rewrap`) or set the old key as HARNESS_MASTER_KEY_PREVIOUS",
            cfg.master_key_version
        );
    }
    let sealed = Sealed {
        nonce,
        ciphertext,
        wrapped_key,
        wrap_nonce,
        key_version,
    };
    let value = crypto::open(&master, &sealed)?;
    Ok(Some(
        String::from_utf8(value).context("secret is not utf-8")?,
    ))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SecretMeta {
    pub name: String,
    pub key_version: i32,
    pub updated_at: String,
    pub legacy: bool,
}

/// Names and versions only — never a value, not even a prefix.
pub async fn list(pool: &PgPool, tenant: &Tenant) -> anyhow::Result<Vec<SecretMeta>> {
    let mut tx = db::begin(pool, tenant).await?;
    let rows: Vec<(String, i32, chrono::DateTime<chrono::Utc>, bool)> = sqlx::query_as(
        "select name, key_version, updated_at, legacy from app_secrets
          where app_id = $1 order by name",
    )
    .bind(tenant.app_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(name, key_version, updated_at, legacy)| SecretMeta {
            name,
            key_version,
            updated_at: updated_at.to_rfc3339(),
            legacy,
        })
        .collect())
}

pub async fn delete(pool: &PgPool, tenant: &Tenant, name: &str) -> anyhow::Result<bool> {
    let mut tx = db::begin(pool, tenant).await?;
    let deleted = sqlx::query("delete from app_secrets where app_id = $1 and name = $2")
        .bind(tenant.app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(deleted.rows_affected() > 0)
}

/// Rewrap every secret from the previous master key to the current one.
///
/// This is the whole rotation: the data keys move, the payloads do not. A row that cannot
/// be unwrapped is reported and left alone — a rotation that half-fails must not destroy
/// the secrets it could not read.
pub async fn rewrap_all(
    pool: &PgPool,
    old_key: &str,
    new_key: &str,
    new_version: i32,
) -> anyhow::Result<(usize, Vec<String>)> {
    let old = crypto::parse_master_key(old_key).context("old master key")?;
    let new = crypto::parse_master_key(new_key).context("new master key")?;

    let apps: Vec<Uuid> = sqlx::query_scalar("select id from apps")
        .fetch_all(pool)
        .await?;
    let mut rewrapped = 0usize;
    let mut failed = Vec::new();

    for app_id in apps {
        let tenant = Tenant::app(app_id);
        let mut tx = db::begin(pool, &tenant).await?;
        let rows: Vec<NamedSealedRow> = sqlx::query_as(
            "select name, nonce, ciphertext, coalesce(wrapped_key,'\\x'::bytea),
                    coalesce(wrap_nonce,'\\x'::bytea), key_version
               from app_secrets where app_id = $1",
        )
        .bind(app_id)
        .fetch_all(&mut *tx)
        .await?;

        for (name, nonce, ciphertext, wrapped_key, wrap_nonce, key_version) in rows {
            let sealed = Sealed {
                nonce,
                ciphertext,
                wrapped_key,
                wrap_nonce,
                key_version,
            };
            match crypto::rewrap(&old, &new, new_version, &sealed) {
                Ok(moved) => {
                    sqlx::query(
                        "update app_secrets
                            set wrapped_key = $3, wrap_nonce = $4, key_version = $5, updated_at = now()
                          where app_id = $1 and name = $2",
                    )
                    .bind(app_id)
                    .bind(&name)
                    .bind(&moved.wrapped_key)
                    .bind(&moved.wrap_nonce)
                    .bind(moved.key_version)
                    .execute(&mut *tx)
                    .await?;
                    rewrapped += 1;
                }
                Err(err) => failed.push(format!("{app_id}/{name}: {err}")),
            }
        }
        tx.commit().await?;
    }

    if rewrapped == 0 && !failed.is_empty() {
        return Err(anyhow!(
            "no secret could be rewrapped — the old key does not match: {}",
            failed.join("; ")
        ));
    }
    Ok((rewrapped, failed))
}
