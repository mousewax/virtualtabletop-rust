use std::sync::Arc;
use std::sync::LazyLock;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::app::AppState;
use crate::error::AppError;
use crate::http::{check_etag_response, weak_etag};
use crate::room::actor::RoomCommand;

const STATE_PUT_LIMIT: u64 = 10 * 1024 * 1024;
const ARCHIVE_UPLOAD_LIMIT: u64 = 500 * 1024 * 1024;

static PARAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9.: _-]+$").expect("valid param regex"));
static FILENAME_CLEAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]").expect("valid filename clean regex"));
static TEMP_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]{8}$").expect("valid temp id regex"));

fn validate_param(val: &str) -> Result<(), AppError> {
    if !val.is_empty() && !PARAM_RE.is_match(val) {
        return Err(AppError::user(403, "Invalid characters in parameters"));
    }
    Ok(())
}

/// Shared download handler used by `/dl/*` and `/s/{link}/{junk}`.
pub async fn send_download_response(
    state: Arc<AppState>,
    room_id: &str,
    state_id: Option<&str>,
    variant_id: Option<&str>,
) -> Result<Response, AppError> {
    let Some(handle) = state.rooms.ensure_room(room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::Download {
            state_id: state_id.map(String::from),
            variant_id: variant_id.map(String::from),
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    let payload = reply_rx.await.map_err(|e| AppError::Internal(e.into()))??;

    let clean_name = FILENAME_CLEAN_RE.replace_all(&payload.name, "_");
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(payload.content_type));
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{clean_name}\"")) {
        headers.insert(CONTENT_DISPOSITION, cd);
    }
    Ok((StatusCode::OK, headers, payload.content).into_response())
}

pub async fn dl_room(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Response, AppError> {
    send_download_response(state, &room_id, None, None).await
}

pub async fn dl_state(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, state_id)): AxumPath<(String, String)>,
) -> Result<Response, AppError> {
    send_download_response(state, &room_id, Some(&state_id), None).await
}

pub async fn dl_variant(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, state_id, variant_id)): AxumPath<(String, String, String)>,
) -> Result<Response, AppError> {
    send_download_response(state, &room_id, Some(&state_id), Some(&variant_id)).await
}

/// `GET /state/{room}` — returns pretty-printed room state with `{ version, gameSettings }` `_meta`.
pub async fn get_state_with_meta(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    handle_get_state(state, &room_id, true, &req_headers).await
}

/// `GET /state/{room}/false` — returns pretty-printed room state without `_meta`.
pub async fn get_state_without_meta(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    handle_get_state(state, &room_id, false, &req_headers).await
}

async fn handle_get_state(
    state: Arc<AppState>,
    room_id: &str,
    include_meta: bool,
    req_headers: &HeaderMap,
) -> Response {
    let Some(handle) = state.rooms.ensure_room(room_id, state.clone()).await else {
        return (StatusCode::NOT_FOUND, "Invalid room.").into_response();
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::GetHttpState {
            include_meta,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    }

    let Ok(value) = reply_rx.await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };

    let mut headers = HeaderMap::new();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    match serde_json::to_vec_pretty(&value) {
        Ok(bytes) => {
            let etag = weak_etag(&bytes);
            if let Some(not_mod) =
                check_etag_response(req_headers, &mut headers, &etag, "no-cache", true)
            {
                return not_mod;
            }
            (StatusCode::OK, headers, bytes).into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `PUT /state/{room}` — replaces active room state via its actor.
pub async fn put_state(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response, AppError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));

    if body.len() as u64 > STATE_PUT_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            STATE_PUT_LIMIT,
        ));
    }

    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&body) else {
        return Ok((StatusCode::OK, headers, "not a valid JSON object").into_response());
    };

    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, headers, "Invalid room.").into_response());
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::SetHttpState {
            state: obj,
            reply: reply_tx,
        })
        .await
        .is_err()
        || reply_rx.await.is_err()
    {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            headers,
            "Internal Server Error",
        )
            .into_response());
    }

    Ok((StatusCode::OK, headers, "OK").into_response())
}

/// `PUT /setLegacyMode/{room}/{name}/{value}`
pub async fn set_legacy_mode(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, name, value)): AxumPath<(String, String, String)>,
) -> Response {
    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return (StatusCode::NOT_FOUND, "Invalid room.").into_response();
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::SetLegacyMode {
            name,
            value,
            reply: reply_tx,
        })
        .await
        .is_err()
        || reply_rx.await.is_err()
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    }
    (StatusCode::OK, "OK").into_response()
}

/// `GET /createTempState/{room}`
pub async fn create_temp_state_get(
    State(state): State<Arc<AppState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Response, AppError> {
    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::CreateTempState {
            temp_id: None,
            file_content: None,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    let suffix = reply_rx.await.map_err(|e| AppError::Internal(e.into()))??;
    Ok((StatusCode::OK, suffix).into_response())
}

/// `PUT /createTempState/{room}/{tempID}`
pub async fn create_temp_state_put(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, temp_id)): AxumPath<(String, String)>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > ARCHIVE_UPLOAD_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            ARCHIVE_UPLOAD_LIMIT,
        ));
    }
    if !TEMP_ID_RE.is_match(&temp_id) {
        return Ok((StatusCode::NOT_FOUND, "Invalid temp ID.").into_response());
    }
    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::CreateTempState {
            temp_id: Some(temp_id),
            file_content: Some(body.to_vec()),
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    let suffix = reply_rx.await.map_err(|e| AppError::Internal(e.into()))??;
    Ok((StatusCode::OK, suffix).into_response())
}

async fn handle_add_state(
    state: Arc<AppState>,
    room_id: String,
    id: String,
    kind: String,
    name: String,
    add_as_variant: Option<String>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > ARCHIVE_UPLOAD_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            ARCHIVE_UPLOAD_LIMIT,
        ));
    }
    validate_param(&id)?;
    if let Some(ref v) = add_as_variant {
        validate_param(v)?;
    }

    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::AddState {
            id,
            kind,
            src: body.to_vec(),
            src_name: name,
            add_as_variant,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    reply_rx.await.map_err(|e| AppError::Internal(e.into()))??;
    Ok((StatusCode::OK, "OK").into_response())
}

pub async fn add_state(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, id, kind, name)): AxumPath<(String, String, String, String)>,
    body: Bytes,
) -> Result<Response, AppError> {
    handle_add_state(state, room_id, id, kind, name, None, body).await
}

pub async fn add_state_variant(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, id, kind, name, add_as_variant)): AxumPath<(
        String,
        String,
        String,
        String,
        String,
    )>,
    body: Bytes,
) -> Result<Response, AppError> {
    handle_add_state(state, room_id, id, kind, name, Some(add_as_variant), body).await
}

/// `GET /saveCurrentState/{room}/{mode}/{name}`
pub async fn save_current_state(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, mode, name)): AxumPath<(String, String, String)>,
) -> Result<Response, AppError> {
    validate_param(&mode)?;
    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::SaveCurrentState {
            mode,
            name,
            reply: reply_tx,
        })
        .await
        .is_err()
        || reply_rx.await.is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    Ok((StatusCode::OK, "OK").into_response())
}

/// `PUT /moveServer/{room}/{returnServer}/{returnState}`
pub async fn move_server(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, return_server, return_state)): AxumPath<(String, String, String)>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > ARCHIVE_UPLOAD_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            ARCHIVE_UPLOAD_LIMIT,
        ));
    }
    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, "Invalid room.").into_response());
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::ReceiveState {
            zip_body: body.to_vec(),
            return_server,
            return_state,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    reply_rx.await.map_err(|e| AppError::Internal(e.into()))??;
    Ok((StatusCode::OK, "OK").into_response())
}
