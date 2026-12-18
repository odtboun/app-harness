use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::Config;
use crate::state::AppState;
use crate::AppError;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String, // internal user id
    pub app: String, // internal app id
    pub ext: String, // the app's own user id
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    /// app.session_epoch at mint time; a bump revokes every older token
    pub kep: i32,
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub app_id: Uuid,
    pub user_id: Uuid,
    pub external_id: String,
}

pub fn issue_token(
    cfg: &Config,
    app_id: Uuid,
    user_id: Uuid,
    external_id: &str,
    ttl: Duration,
    session_epoch: i32,
) -> Result<(String, i64), AppError> {
    let now = Utc::now();
    let exp = (now + ttl).timestamp();
    let claims = Claims {
        sub: user_id.to_string(),
        app: app_id.to_string(),
        ext: external_id.to_string(),
        iat: now.timestamp(),
        exp,
        jti: Uuid::new_v4().to_string(),
        kep: session_epoch,
    };
    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(cfg.jwt_secret.as_bytes()),
    )
    .map_err(|e| AppError::Other(anyhow::anyhow!("jwt encode: {e}")))?;
    Ok((token, exp))
}

pub fn decode_token(cfg: &Config, token: &str) -> Result<Claims, AppError> {
    let data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(cfg.jwt_secret.as_bytes()),
        &Validation::new(Algorithm::HS256),
    )
    .map_err(|_| AppError::Unauthorized("invalid or expired token".into()))?;
    Ok(data.claims)
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| AppError::Unauthorized("missing bearer token".into()))?;
        let claims = decode_token(&state.cfg, token)?;
        let app_id: Uuid = claims
            .app
            .parse()
            .map_err(|_| AppError::Unauthorized("bad app claim".into()))?;
        // A disabled app answers 403 on every authenticated call, before any work.
        require_app_enabled(state, app_id).await?;
        // key rotation bumps the epoch; any token minted before it is dead
        if let Some(current) = state.session_epoch(app_id).await {
            if claims.kep != current {
                return Err(AppError::Unauthorized(
                    "session revoked by a key rotation; mint a new one".into(),
                ));
            }
        }
        Ok(AuthUser {
            app_id,
            user_id: claims
                .sub
                .parse()
                .map_err(|_| AppError::Unauthorized("bad user claim".into()))?,
            external_id: claims.ext,
        })
    }
}

/// The operator's off-switch: a disabled app stays intact (keys, runs, artifacts) but
/// every customer-facing path refuses with a typed 403 `app_disabled`.
pub async fn require_app_enabled(state: &AppState, app_id: Uuid) -> Result<(), AppError> {
    let row: Option<Option<chrono::DateTime<chrono::Utc>>> =
        sqlx::query_scalar("select disabled_at from apps where id = $1")
            .bind(app_id)
            .fetch_optional(&state.pool)
            .await?;
    match row {
        None => Err(AppError::NotFound("app not found".into())),
        Some(Some(_)) => Err(AppError::AppDisabled(
            "app_disabled: this app is disabled; contact the operator".into(),
        )),
        Some(None) => Ok(()),
    }
}

pub fn hash_secret(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn generate_key(prefix: &str) -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}

/// App secret key auth for the control plane (`x-secret-key: sk_...`).
pub async fn require_app_secret(
    state: &AppState,
    app_id: Uuid,
    headers: &HeaderMap,
) -> Result<(), AppError> {
    let key = headers
        .get("x-secret-key")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::Unauthorized("missing x-secret-key".into()))?;
    let row: Option<(String, Option<chrono::DateTime<chrono::Utc>>)> =
        sqlx::query_as("select secret_key_hash, disabled_at from apps where id = $1")
            .bind(app_id)
            .fetch_optional(&state.pool)
            .await?;
    match row {
        Some((_, Some(_))) => Err(AppError::AppDisabled(
            "app_disabled: this app is disabled; contact the operator".into(),
        )),
        Some((stored, None)) if stored == hash_secret(key) => Ok(()),
        Some((_, None)) => Err(AppError::Forbidden("secret key does not match app".into())),
        None => Err(AppError::NotFound("app not found".into())),
    }
}

pub fn require_bootstrap_admin(cfg: &Config, headers: &HeaderMap) -> Result<(), AppError> {
    let key = headers
        .get("x-admin-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if key.is_empty() || key != cfg.admin_key {
        return Err(AppError::Unauthorized("bad admin key".into()));
    }
    Ok(())
}

/// True when the request carries the bootstrap admin key (`x-admin-key`).
pub fn is_bootstrap_admin(cfg: &Config, headers: &HeaderMap) -> bool {
    require_bootstrap_admin(cfg, headers).is_ok()
}

/// Accepts either the deployment's bootstrap admin key (operator access) or this app's own
/// `x-secret-key`. Returns `true` when the caller is the operator. The operator path exists
/// so the hosted control plane can read runs and change plan limits without holding a
/// customer's secret key.
pub async fn authorize_app_operator(
    state: &AppState,
    app_id: Uuid,
    headers: &HeaderMap,
) -> Result<bool, AppError> {
    if is_bootstrap_admin(&state.cfg, headers) {
        return Ok(true);
    }
    require_app_secret(state, app_id, headers).await?;
    Ok(false)
}

/// HMAC-signed artifact URLs so a React Native <Image> can load bytes without headers.
pub fn sign_artifact(secret: &str, artifact_id: Uuid, app_id: Uuid, expires_at: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("{artifact_id}:{app_id}:{expires_at}").as_bytes());
    format!("{expires_at}.{}", hex::encode(mac.finalize().into_bytes()))
}

pub fn verify_artifact_signature(secret: &str, artifact_id: Uuid, app_id: Uuid, sig: &str) -> bool {
    let Some((exp, mac)) = sig.split_once('.') else {
        return false;
    };
    let Ok(exp) = exp.parse::<i64>() else {
        return false;
    };
    if Utc::now().timestamp() > exp {
        return false;
    }
    let mut hasher = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    hasher.update(format!("{artifact_id}:{app_id}:{exp}").as_bytes());
    let expected = hex::encode(hasher.finalize().into_bytes());
    // constant-time-ish comparison
    expected.len() == mac.len()
        && expected
            .bytes()
            .zip(mac.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}
