use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    QuotaExceeded(String),
    /// `rate_limited` — too many requests from this app right now (not a spend limit).
    #[error("{0}")]
    RateLimited(String),
    #[error("{0}")]
    Unprocessable(String),
    /// `media_unsupported` — the modality is not accepted by the configured provider
    /// and there is no hook that converts it. Raised **before** the provider call, and
    /// before a run is queued (MEDIA.md §9, §10.3).
    #[error("{0}")]
    MediaUnsupported(String),
    /// `media_invalid` — bad mime, unknown ref, missing metadata for the modality.
    #[error("{0}")]
    MediaInvalid(String),
    /// `media_too_large` — over the per-run or per-attachment limits (MEDIA.md §7).
    #[error("{0}")]
    MediaTooLarge(String),
    /// `media_provider_error` — the media provider itself failed; retryable per its status.
    #[error("{0}")]
    MediaProviderError(String),
    /// `model_unsupported` — this deployment has no usable binding for the capability, or
    /// the binding it has cannot run right now (a missing key, an unimplemented transport).
    /// `MODEL_BINDINGS.md` §5: `GET /v1/models` reports the same fact as `available: false`,
    /// and an invoke is a typed 4xx **before** a run is queued — never a 500.
    #[error("{0}")]
    ModelUnsupported(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn media_unsupported(message: impl Into<String>) -> Self {
        Self::MediaUnsupported(format!("media_unsupported: {}", message.into()))
    }
    pub fn media_invalid(message: impl Into<String>) -> Self {
        Self::MediaInvalid(format!("media_invalid: {}", message.into()))
    }
    pub fn media_too_large(message: impl Into<String>) -> Self {
        Self::MediaTooLarge(format!("media_too_large: {}", message.into()))
    }
    pub fn media_provider_error(message: impl Into<String>) -> Self {
        Self::MediaProviderError(format!("media_provider_error: {}", message.into()))
    }
    pub fn model_unsupported(message: impl Into<String>) -> Self {
        Self::ModelUnsupported(format!("model_unsupported: {}", message.into()))
    }

    pub fn code(&self) -> &'static str {
        match self {
            AppError::BadRequest(_) => "invalid_request",
            AppError::Unauthorized(_) => "unauthorized",
            AppError::Forbidden(_) => "forbidden",
            AppError::NotFound(_) => "not_found",
            AppError::Conflict(_) => "conflict",
            AppError::QuotaExceeded(_) => "quota_exceeded",
            AppError::RateLimited(_) => "rate_limited",
            AppError::Unprocessable(_) => "unprocessable",
            AppError::MediaUnsupported(_) => "media_unsupported",
            AppError::MediaInvalid(_) => "media_invalid",
            AppError::MediaTooLarge(_) => "media_too_large",
            AppError::MediaProviderError(_) => "media_provider_error",
            AppError::ModelUnsupported(_) => "model_unsupported",
            AppError::Sqlx(sqlx::Error::RowNotFound) => "not_found",
            _ => "internal_error",
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            AppError::Forbidden(_) => StatusCode::FORBIDDEN,
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::Conflict(_) => StatusCode::CONFLICT,
            AppError::QuotaExceeded(_) => StatusCode::PAYMENT_REQUIRED,
            AppError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            AppError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            // A modality nobody supports is a request the caller can fix, so 422;
            // a mime outside the allowlist is a bad request, so 400; a size is 413.
            AppError::MediaUnsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::MediaInvalid(_) => StatusCode::BAD_REQUEST,
            AppError::MediaTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::MediaProviderError(_) => StatusCode::BAD_GATEWAY,
            // A capability this deployment cannot run is a request the caller can fix by
            // asking `GET /v1/models` — not a server fault.
            AppError::ModelUnsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::Sqlx(sqlx::Error::RowNotFound) => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = match &self {
            AppError::Sqlx(sqlx::Error::RowNotFound) => "not found".to_string(),
            other => other.to_string(),
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "internal error");
        }
        (
            status,
            Json(json!({ "error": { "code": self.code(), "message": message } })),
        )
            .into_response()
    }
}
