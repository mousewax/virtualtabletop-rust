use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{Extensions, StatusCode};
use axum::response::{IntoResponse, Response};
use rand::Rng;
use serde_json::Value;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::app::AppState;
use crate::error::AppError;
use crate::file_writer::write_file_atomic;
use crate::logging;

const CLIENT_ERROR_LIMIT: u64 = 50 * 1024 * 1024;
const FEEDBACK_COOLDOWN: Duration = Duration::from_secs(15);

fn random_error_id() -> String {
    let mut rng = rand::thread_rng();
    (0..8)
        .map(|_| {
            let n: u8 = rng.gen_range(0..36);
            if n < 10 {
                (b'0' + n) as char
            } else {
                (b'a' + (n - 10)) as char
            }
        })
        .collect()
}

/// `PUT /clientError` — saves crash/feedback reports with a 15s per-IP cooldown for feedback.
pub async fn client_error(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > CLIENT_ERROR_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            CLIENT_ERROR_LIMIT,
        ));
    }

    let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
        return Ok((StatusCode::OK, "not a valid JSON object").into_response());
    };
    let Some(obj) = parsed.as_object() else {
        return Ok((StatusCode::OK, "not a valid JSON object").into_response());
    };

    let report_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if report_type == "feedback" {
        let ip = extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        if state.feedback_cooldowns.len() > 1000 {
            let now = Instant::now();
            state
                .feedback_cooldowns
                .retain(|_, last| now.duration_since(*last) <= FEEDBACK_COOLDOWN);
        }
        let now = Instant::now();
        if let Some(last) = state.feedback_cooldowns.get(&ip) {
            if now.duration_since(*last) < FEEDBACK_COOLDOWN {
                return Ok((
                    StatusCode::OK,
                    "Please wait a few seconds before sending more feedback.",
                )
                    .into_response());
            }
        }
        state.feedback_cooldowns.insert(ip, now);
    }

    let error_id = random_error_id();
    let target = state
        .config
        .directory("save")
        .join("errors")
        .join(format!("{error_id}.json"));
    let pretty = serde_json::to_vec_pretty(&parsed)?;
    write_file_atomic(&target, &pretty)?;

    let message = obj.get("message").and_then(Value::as_str).unwrap_or("");
    let label = if report_type == "feedback" {
        "Feedback"
    } else {
        "ERROR: Client error"
    };
    logging::log(&format!("{label} {error_id}: {message}"));
    Ok((StatusCode::OK, error_id).into_response())
}

/// `POST /heapsnapshot` — V8-specific in Node; explicitly flagged with 501 in Rust.
pub async fn heapsnapshot() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        "V8 heap snapshots are not supported by the Rust server.",
    )
        .into_response()
}

/// `POST /quit` — triggers graceful shutdown (unloads active rooms and writes statistics).
pub async fn quit(State(state): State<Arc<AppState>>) -> Response {
    state.shutdown_notify.notify_waiters();
    (StatusCode::OK, "OK").into_response()
}
