use axum::{http::StatusCode, response::IntoResponse};
use serde::Serialize;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct JsonError {
    pub message: String,
    pub status: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// Invalid or incomplete startup configuration
    #[error("configuration error: {0}")]
    Config(String),
    /// IO-related failures.
    #[error("{0}")]
    IoError(#[from] std::io::Error),
    /// Errors initialization the tracing subscriber.
    #[error("{0}")]
    TryInitError(#[from] tracing_subscriber::util::TryInitError),
    #[error("{0}")]
    ServiceUnavailable(String),
    /// The request was malformed or could not be interpreted by the parser.
    #[error("{0}")]
    BadRequest(String),
    /// Input validation failed (e.g. invalid query param type).
    #[error("{0}")]
    UnprocessableEntity(String),
    /// An unexpected internal failure.
    #[error("{0}")]
    InternalServerError(String),
    /// An external API returned data that doesn't meet our minimymm quality thresholds.
    #[error("{0}")]
    UpstreamInvalidResponse(String),
    /// The requested resource (e.g., a specific profile ID) was not found.
    #[error("{0}")]
    NotFound(String),
    /// Authentication failed (missing, invalid, or expired token).
    #[error("{0}")]
    Unauthorized(String),
    /// Authenticated but not permitted to perform this action.
    #[error("{0}")]
    Forbidden(String),
    /// The resource changed since the client last read it.
    #[error("{0}")]
    Conflict(String),
    /// Rate limit exceeded for this client.
    #[error("{0}")]
    TooManyRequests(String),
    /// Rate limit
    #[error("{retry_after_secs}")]
    RateLimitExceeded { retry_after_secs: u64 },
}

impl AppError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Config(_)
            | Self::InternalServerError(_)
            | Self::IoError(_)
            | Self::TryInitError(_) => 500,
            Self::Conflict(_) => 409,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::RateLimitExceeded {
                retry_after_secs: _,
            }
            | Self::TooManyRequests(_) => 429,
            Self::ServiceUnavailable(_) => 503,
            Self::UpstreamInvalidResponse(_) => 502,
            Self::Unauthorized(_) => 401,
            Self::UnprocessableEntity(_) => 422,
        }
    }

    fn to_json_error(&self) -> JsonError {
        let server_failure_msg = "Server failure".to_string();
        let message = match self {
            Self::Config(m) | Self::InternalServerError(m) => {
                tracing::error!("{m}");
                server_failure_msg
            }
            Self::IoError(m) => {
                tracing::error!("{m}");
                server_failure_msg
            }
            Self::TryInitError(m) => {
                tracing::error!("{m}");
                server_failure_msg
            }
            Self::ServiceUnavailable(m) => {
                tracing::error!("{m}");
                server_failure_msg
            }
            Self::UpstreamInvalidResponse(api) => {
                tracing::error!("{api} returned an invalid response");
                server_failure_msg
            }
            Self::RateLimitExceeded { retry_after_secs } => {
                tracing::error!("Rate limit exceeded. Retry after {retry_after_secs}");
                format!("Rate limit exceeded. Retry after {retry_after_secs}")
            }
            Self::BadRequest(m)
            | Self::Conflict(m)
            | Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::TooManyRequests(m)
            | Self::Unauthorized(m)
            | Self::UnprocessableEntity(m) => m.to_string(),
        };

        JsonError {
            message,
            status: self.status_code().to_string(),
        }
    }
}

impl From<reqwest::Error> for AppError {
    fn from(value: reqwest::Error) -> Self {
        Self::ServiceUnavailable(value.to_string())
    }
}

impl From<sqlx::Error> for AppError {
    fn from(value: sqlx::Error) -> Self {
        match &value {
            sqlx::Error::Database(error) => match error.code().as_deref() {
                Some("23505") | Some("55000") => {
                    Self::Conflict("resource conflicts with existing immutable state".to_string())
                }
                Some("23503") | Some("23514") | Some("22001") => Self::UnprocessableEntity(
                    "request violates publication constraints".to_string(),
                ),
                _ => Self::ServiceUnavailable(value.to_string()),
            },
            _ => Self::ServiceUnavailable(value.to_string()),
        }
    }
}

impl From<sqlx::migrate::MigrateError> for AppError {
    fn from(value: sqlx::migrate::MigrateError) -> Self {
        Self::ServiceUnavailable(value.to_string())
    }
}

impl From<redis::RedisError> for AppError {
    fn from(value: redis::RedisError) -> Self {
        Self::ServiceUnavailable(value.to_string())
    }
}

impl From<std::boxed::Box<dyn std::error::Error + Send + Sync>> for AppError {
    fn from(value: std::boxed::Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::ServiceUnavailable(value.to_string())
    }
}

pub type HttpResult<T> = std::result::Result<T, AppError>;

impl IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        let status =
            StatusCode::from_u16(self.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, axum::Json(self.to_json_error())).into_response()
    }
}
