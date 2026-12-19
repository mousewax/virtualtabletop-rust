use std::fs;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{CONTENT_TYPE, ETAG};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::app::AppState;
use crate::asset_type;
use crate::config::Config;
use crate::error::AppError;
use crate::http::{if_none_match_matches, set_immutable_cache_headers};
use crate::importers::{store_asset_if_missing, MAX_ASSET_BYTES};
use crate::logging;

const ASSET_CACHE_SECS: u64 = 31_536_000;

/// `POST /assetcheck` — checks which content-addressed assets exist on the server.
pub async fn asset_check(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > MAX_ASSET_BYTES {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            MAX_ASSET_BYTES,
        ));
    }

    let parsed: Value =
        serde_json::from_slice(&body).map_err(|_| AppError::user(400, "Invalid JSON"))?;
    let mut out = Map::new();
    if let Some(items) = parsed.as_array() {
        for item in items {
            if let Some(asset) = item.as_str() {
                if Config::is_valid_asset_name(asset) {
                    let exists = state.config.resolve_asset(asset).is_some();
                    out.insert(asset.to_string(), Value::Bool(exists));
                }
            }
        }
    }

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok((
        StatusCode::OK,
        headers,
        serde_json::to_vec(&Value::Object(out))?,
    )
        .into_response())
}

/// `GET /assets/{name}` — serves a content-addressed asset with magic-byte Content-Type sniffing.
pub async fn get_asset(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    if !Config::is_valid_asset_name(&name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(path) = state.config.resolve_asset(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let etag = format!("\"{name}\"");
    let mut headers = HeaderMap::new();
    set_immutable_cache_headers(&mut headers, ASSET_CACHE_SECS);
    if let Ok(val) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, val);
    }
    if if_none_match_matches(&req_headers, &etag) {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }

    let Ok(content) = fs::read(&path) else {
        logging::log(&format!("WARNING: Could not load asset {name}"));
        return StatusCode::NOT_FOUND.into_response();
    };

    if let Some(mime) = asset_type::content_type(&content) {
        if let Ok(val) = HeaderValue::from_str(mime) {
            headers.insert(CONTENT_TYPE, val);
        }
    } else {
        logging::log(&format!("WARNING: Unknown file type of asset {name}"));
    }
    (StatusCode::OK, headers, content).into_response()
}

/// `PUT /asset` — stores a raw uploaded asset deduplicated by signed CRC32 + byte length.
pub async fn put_asset(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > MAX_ASSET_BYTES {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            MAX_ASSET_BYTES,
        ));
    }
    let filename = store_asset_if_missing(&state.config, &body)?;
    Ok((StatusCode::OK, format!("/assets/{filename}")).into_response())
}

/// `PUT /asset/{link}` — fetches an external asset URL and stores it content-addressed.
pub async fn put_asset_from_link(
    State(state): State<Arc<AppState>>,
    AxumPath(link): AxumPath<String>,
) -> Response {
    let resp = match state.http_client.get(&link).send().await {
        Ok(r) => r,
        Err(_) => {
            return (StatusCode::NOT_FOUND, "Downloading external asset failed.").into_response();
        }
    };
    let content = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => {
            return (StatusCode::NOT_FOUND, "Downloading external asset failed.").into_response();
        }
    };
    match store_asset_if_missing(&state.config, &content) {
        Ok(filename) => (StatusCode::OK, format!("/assets/{filename}")).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Downloading external asset failed.").into_response(),
    }
}
