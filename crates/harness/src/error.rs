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
    /// `monthly_runs_exceeded` — the app has used its `limits.runs_per_month` allowance.
    /// Distinct from `quota_exceeded` (spend) so a client can tell the difference.
    #[error("{0}")]
    MonthlyRunsExceeded(String),
    /// `storage_quota_exceeded` — writing this artifact/attachment would exceed
    /// `limits.storage_bytes`. Raised before any bytes are stored.
    #[error("{0}")]
    StorageQuotaExceeded(String),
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
    /// `provider_error` — a text provider (OpenRouter) call failed. Separate from
    /// `media_provider_error` so a bad provider key is not reported as a media fault.
    #[error("{0}")]
    ProviderError(String),
    /// `model_unsupported` — this deployment has no usable binding for the capability, or
    /// the binding it has cannot run right now (a missing key, an unimplemented transport).
    /// `MODEL_BINDINGS.md` §5: `GET /v1/models` reports the same fact as `available: false`,
    /// and an invoke is a typed 4xx **before** a run is queued — never a 500.
    #[error("{0}")]
    ModelUnsupported(String),
    /// `app_disabled` — the operator suspended this app (nonpayment/cancellation/abuse).
    /// 403 so a client can stop retrying; data is untouched until re-enabled or deleted.
    #[error("{0}")]
    AppDisabled(String),
    /// `tool_indeterminate` — a side-effecting tool was in flight across a crash and
    /// its mode is `unreconcilable`; the run fails rather than executing it again.
    #[error("{0}")]
    ToolIndeterminate(String),
    /// `tool_invalid` — a hosted tool declaration / executor configuration is invalid.
    #[error("{0}")]
    ToolInvalid(String),
    /// `tool_args_invalid` — arguments did not match the tool's declared JSON schema.
    #[error("{0}")]
    ToolArgsInvalid(String),
    /// `tool_loop_exceeded` — the model kept asking for tools past the bounded loop.
    #[error("{0}")]
    ToolLoopExceeded(String),
    /// `tool_unavailable` — a client-side tool is not available on this deployment.
    #[error("{0}")]
    ToolUnavailable(String),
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
    pub fn provider_error(message: impl Into<String>) -> Self {
        Self::ProviderError(format!("provider_error: {}", message.into()))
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
            AppError::MonthlyRunsExceeded(_) => "monthly_runs_exceeded",
            AppError::StorageQuotaExceeded(_) => "storage_quota_exceeded",
            AppError::RateLimited(_) => "rate_limited",
            AppError::Unprocessable(_) => "unprocessable",
            AppError::MediaUnsupported(_) => "media_unsupported",
            AppError::MediaInvalid(_) => "media_invalid",
            AppError::MediaTooLarge(_) => "media_too_large",
            AppError::MediaProviderError(_) => "media_provider_error",
            AppError::ProviderError(_) => "provider_error",
            AppError::ModelUnsupported(_) => "model_unsupported",
            AppError::ToolIndeterminate(_) => "tool_indeterminate",
            AppError::ToolInvalid(_) => "tool_invalid",
            AppError::ToolArgsInvalid(_) => "tool_args_invalid",
            AppError::ToolLoopExceeded(_) => "tool_loop_exceeded",
            AppError::ToolUnavailable(_) => "tool_unavailable",
            AppError::AppDisabled(_) => "app_disabled",
            AppError::Sqlx(sqlx::Error::RowNotFound) => "not_found",
            _ => "internal_error",
        }
    }

    /// Errors that must not be retried by the worker. A retry after an
    /// `unreconcilable` intent would be exactly the double side effect the mode
    /// exists to prevent.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            AppError::ToolIndeterminate(_)
                | AppError::ToolInvalid(_)
                | AppError::ToolArgsInvalid(_)
                | AppError::ToolLoopExceeded(_)
                | AppError::ToolUnavailable(_)
        )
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
            AppError::MonthlyRunsExceeded(_) => StatusCode::PAYMENT_REQUIRED,
            AppError::StorageQuotaExceeded(_) => StatusCode::PAYMENT_REQUIRED,
            AppError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            AppError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            // A modality nobody supports is a request the caller can fix, so 422;
            // a mime outside the allowlist is a bad request, so 400; a size is 413.
            AppError::MediaUnsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::MediaInvalid(_) => StatusCode::BAD_REQUEST,
            AppError::MediaTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::MediaProviderError(_) => StatusCode::BAD_GATEWAY,
            AppError::ProviderError(_) => StatusCode::BAD_GATEWAY,
            // A capability this deployment cannot run is a request the caller can fix by
            // asking `GET /v1/models` — not a server fault.
            AppError::ModelUnsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::ToolIndeterminate(_) => StatusCode::BAD_GATEWAY,
            AppError::ToolInvalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::ToolArgsInvalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::ToolLoopExceeded(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::ToolUnavailable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::AppDisabled(_) => StatusCode::FORBIDDEN,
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
