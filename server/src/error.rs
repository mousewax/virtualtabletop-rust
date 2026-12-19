use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use thiserror::Error;

/// Format byte counts identically to `fileSize()` in `server/logging.mjs`.
pub fn format_file_size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        let mib = (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0;
        // PARITY: JS `+(x.toFixed(1))` drops trailing `.0`
        if (mib - mib.trunc()).abs() < f64::EPSILON {
            format!("{} MiB", mib as i64)
        } else {
            format!("{mib:.1} MiB")
        }
    } else {
        let kib = (bytes as f64 / 1024.0).ceil() as u64;
        format!("{kib} KiB")
    }
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{message}")]
    User { code: StatusCode, message: String },

    #[error("payload too large")]
    PayloadTooLarge { length: Option<u64>, limit: u64 },

    #[error("not found")]
    NotFound,

    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl AppError {
    pub fn user(code: u16, message: impl Into<String>) -> Self {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::User {
            code: status,
            message: message.into(),
        }
    }

    pub fn too_large(length: Option<u64>, limit: u64) -> Self {
        Self::PayloadTooLarge { length, limit }
    }
}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::Internal(err.into())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::Internal(err.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            AppError::User { code, message } => (code, message).into_response(),
            AppError::PayloadTooLarge { length, limit } => {
                let size = match length {
                    Some(n) => format_file_size(n),
                    None => "bigger".to_string(),
                };
                let msg = format!(
                    "The file is {size} - the limit is {}.",
                    format_file_size(limit)
                );
                (StatusCode::PAYLOAD_TOO_LARGE, msg).into_response()
            }
            AppError::NotFound => StatusCode::NOT_FOUND.into_response(),
            AppError::Internal(err) => {
                tracing::error!(error = %err, "Internal server error");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            }
        }
    }
}
