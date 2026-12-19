use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, VARY};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::Value;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::app::AppState;
use crate::http::{
    check_etag_response, negotiated_encoding, set_cache_headers, weak_etag, NegotiatedEncoding,
};

static ROOM_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("valid room id regex"));

pub async fn root_redirect(State(state): State<Arc<AppState>>) -> Response {
    let target = state.empty_room_id();
    let mut headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(&target) {
        headers.insert(axum::http::header::LOCATION, val);
    }
    // PARITY: Express `res.redirect()` defaults to 302 Found (not Axum's 303 See Other).
    (StatusCode::FOUND, headers).into_response()
}

pub async fn fonts_css(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let path = state.config.root().join("client/css/fonts.css");
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = weak_etag(&bytes);
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/css"));
    if let Some(not_mod) = check_etag_response(
        &headers,
        &mut res_headers,
        &etag,
        "public, max-age=300, must-revalidate",
        true,
    ) {
        return not_mod;
    }
    (StatusCode::OK, res_headers, bytes).into_response()
}

pub async fn fonts_dir_index(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let path = state.config.root().join("assets/fonts");
    let mut res = match tower_http::services::ServeDir::new(path).oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    };
    set_cache_headers(res.headers_mut(), 300);
    res
}

pub async fn symbols_json(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) = check_etag_response(
        &headers,
        &mut res_headers,
        &state.bundles.symbols_json_etag,
        "no-cache",
        true,
    ) {
        return not_mod;
    }

    match negotiated_encoding(&headers) {
        NegotiatedEncoding::Brotli => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
            return (
                StatusCode::OK,
                res_headers,
                state.bundles.symbols_json_br.clone(),
            )
                .into_response();
        }
        NegotiatedEncoding::Gzip => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            return (
                StatusCode::OK,
                res_headers,
                state.bundles.symbols_json_gz.clone(),
            )
                .into_response();
        }
        NegotiatedEncoding::Identity => {}
    }

    let path = state.config.root().join("assets/fonts/symbols.json");
    let mut res = match ServeFile::new(path).oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    };
    res.headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(etag_val) = HeaderValue::from_str(&state.bundles.symbols_json_etag) {
        res.headers_mut().insert(axum::http::header::ETAG, etag_val);
    }
    res
}

pub async fn script_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if name != "fflate" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut res_headers = HeaderMap::new();
    res_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/javascript"),
    );
    send_minified(
        &headers,
        res_headers,
        &state.bundles.fflate_js_etag,
        state.bundles.fflate_js.clone(),
        state.bundles.fflate_js_gz.clone(),
        state.bundles.fflate_js_br.clone(),
    )
}

pub async fn edit_js(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/javascript"));
    if let Ok(val) = HeaderValue::from_str(&state.server_start.to_string()) {
        res_headers.insert("x-server-start", val);
    }

    // Check serverStart mismatch -> 409 Conflict BEFORE evaluating If-None-Match (304).
    if let Some(requested_start) = query.get("serverStart") {
        if requested_start != &state.server_start.to_string() {
            let msg = format!(
                "// this server is running build {} and has no editor for the build that was asked for",
                state.server_start
            );
            return (StatusCode::CONFLICT, res_headers, msg).into_response();
        }
    }

    send_minified(
        &headers,
        res_headers,
        &state.bundles.editor_js_etag,
        state.bundles.editor_js.clone(),
        state.bundles.editor_js_gz.clone(),
        state.bundles.editor_js_br.clone(),
    )
}

pub async fn game_route_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(pl_name): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    serve_room_html(&state, &headers, None, Some(("games", &pl_name)), false)
}

pub async fn game_share_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((share_id, _name)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    serve_room_html(&state, &headers, None, Some(("games", &share_id)), false)
}

pub async fn tutorial_route_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(pl_name): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    serve_room_html(&state, &headers, None, Some(("tutorials", &pl_name)), true)
}

pub async fn game_share_with_room_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((share_id, _name, room_in_path)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    if !room_in_path.starts_with("ROOM:") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_room_html(&state, &headers, None, Some(("games", &share_id)), false)
}

pub async fn tutorial_with_room_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((pl_name, room_in_path)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !room_in_path.starts_with("ROOM:") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_room_html(&state, &headers, None, Some(("tutorials", &pl_name)), true)
}

pub async fn library_route_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((folder, pl_name)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    serve_room_html(&state, &headers, None, Some((&folder, &pl_name)), false)
}

/// Fallback handler replicating Express's static-first then `/:room` precedence.
pub async fn static_or_room_fallback(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    let raw_path = uri.path();
    let rel_path = raw_path.trim_start_matches('/');

    // 1. Check `<root>/client/<rel_path>` first, matching `router.use('/', express.static('client'))`.
    if let Some(safe_path) = resolve_safe_child(&state.config.root().join("client"), rel_path) {
        if safe_path.is_file() {
            return match ServeFile::new(safe_path).oneshot(req).await {
                Ok(r) => r.into_response(),
                Err(_) => StatusCode::NOT_FOUND.into_response(),
            };
        }
    }

    // 2. Only single-segment paths match Express's `router.get('/:room', gameRoomHandler)`.
    if rel_path.is_empty() || rel_path.contains('/') {
        return StatusCode::NOT_FOUND.into_response();
    }

    let mut room_id = rel_path.to_string();
    if !state.config.get_bool_strict_js("roomNamesCaseSensitive") {
        room_id = room_id.to_lowercase();
    }
    if !ROOM_ID_RE.is_match(&room_id) {
        return (StatusCode::OK, "Invalid characters in room ID.").into_response();
    }

    serve_room_html(&state, &headers, Some(&room_id), None, false)
}

fn serve_room_html(
    state: &AppState,
    headers: &HeaderMap,
    room_id: Option<&str>,
    share_hint: Option<(&str, &str)>,
    is_tutorial: bool,
) -> Response {
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if state.crawlers.is_bot(ua) {
        return bot_og_response(state, room_id, share_hint, is_tutorial);
    }

    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
    send_minified(
        headers,
        res_headers,
        &state.bundles.room_html_etag,
        state.bundles.room_html.clone(),
        state.bundles.room_html_gz.clone(),
        state.bundles.room_html_br.clone(),
    )
}

fn bot_og_response(
    state: &AppState,
    room_id: Option<&str>,
    share_hint: Option<(&str, &str)>,
    is_tutorial: bool,
) -> Response {
    let server_name = state.config.get_str("serverName");
    let external_url = state.config.get_str("externalURL");
    let mut og = format!("<meta property=\"og:title\" content=\"{server_name}\" />");

    let game_meta = if let Some(rid) = room_id {
        read_active_game_meta(state, rid)
    } else if let Some((folder, id_or_slug)) = share_hint {
        // PARITY: In server.mjs:494, `String(req.params.room)` turns undefined into "undefined"
        // on share/library routes. Here we serve proper OG tags for share/library links when
        // room_id is None, matching the intended else-branch of gameRoomHandler.
        let key = if state
            .shared_links
            .get(&format!("/s/{id_or_slug}"))
            .is_some()
        {
            id_or_slug.to_string()
        } else {
            format!("PL:{folder}:{id_or_slug}")
        };
        crate::http::api::lookup_share_details(state, &key)
    } else {
        None
    };

    let default_img = format!("{external_url}/i/branding/android-512.png");
    match game_meta {
        Some(meta) => {
            let name = meta.get("name").and_then(Value::as_str).unwrap_or("a game");
            let img = meta
                .get("image")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!("{external_url}/{}", s.strip_prefix('/').unwrap_or(s)))
                .unwrap_or(default_img);
            let desc = if room_id.is_some() {
                format!("Come play the game {name} with me!")
            } else if is_tutorial {
                format!("Come look at the tutorial {name}!")
            } else {
                format!("Come play the game {name} with your friends!")
            };
            og.push_str(&format!(
                "<meta property=\"og:description\" content=\"{desc}\" />"
            ));
            og.push_str(&format!("<meta property=\"og:image\" content=\"{img}\" />"));
        }
        None => {
            let desc = if room_id.is_some() {
                "Come play with me!"
            } else {
                "Come play with your friends!"
            };
            og.push_str(&format!(
                "<meta property=\"og:description\" content=\"{desc}\" />"
            ));
            og.push_str(&format!(
                "<meta property=\"og:image\" content=\"{default_img}\" />"
            ));
        }
    }

    og.push_str("<p>Your browser identifies as a bot and therefor only receives metadata. Please use a different browser and/or <a href=\"https://github.com/ArnoldSmith86/virtualtabletop/issues/new\">open an issue on GitHub</a>.</p>");

    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
    (StatusCode::OK, res_headers, og).into_response()
}

fn read_active_game_meta(state: &AppState, room_id: &str) -> Option<Value> {
    let path = state
        .config
        .directory("save")
        .join("rooms")
        .join(format!("{room_id}.json"));
    let raw = fs::read(path).ok()?;
    let room: Value = serde_json::from_slice(&raw).ok()?;
    let meta = room.get("_meta")?;
    let state_id = meta.get("activeState")?.get("stateID")?.as_str()?;
    if let Some(s) = meta.get("states").and_then(|st| st.get(state_id)) {
        return Some(s.clone());
    }
    state
        .public_library
        .get_games(&state.config, &state.statistics)
        .get(state_id)
        .cloned()
}

fn send_minified(
    req_headers: &HeaderMap,
    mut res_headers: HeaderMap,
    etag: &str,
    plain: bytes::Bytes,
    gzipped: bytes::Bytes,
    brotli: bytes::Bytes,
) -> Response {
    if let Some(not_mod) =
        check_etag_response(req_headers, &mut res_headers, etag, "no-cache", true)
    {
        return not_mod;
    }
    match negotiated_encoding(req_headers) {
        NegotiatedEncoding::Brotli => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
            (StatusCode::OK, res_headers, brotli).into_response()
        }
        NegotiatedEncoding::Gzip => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            (StatusCode::OK, res_headers, gzipped).into_response()
        }
        NegotiatedEncoding::Identity => (StatusCode::OK, res_headers, plain).into_response(),
    }
}

fn resolve_safe_child(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    let mut result = base.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => result.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(result)
}
