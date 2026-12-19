pub mod api;
pub mod assets;
pub mod state;
pub mod static_routes;
pub mod util;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE, ETAG, EXPIRES,
    IF_NONE_MATCH, VARY,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, options, post, put};
use axum::Router;
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::app::AppState;
use crate::ws;

const MIN_COMPRESS_BYTES: u16 = 512;

/// Negotiated HTTP content encoding honoring `q=...` weights (`br` > `gzip` > `identity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedEncoding {
    Identity,
    Gzip,
    Brotli,
}

/// Parse `Accept-Encoding` quality values and pick the best supported encoding.
pub fn negotiated_encoding(headers: &HeaderMap) -> NegotiatedEncoding {
    let Some(val) = headers.get(axum::http::header::ACCEPT_ENCODING) else {
        return NegotiatedEncoding::Identity;
    };
    let Ok(s) = val.to_str() else {
        return NegotiatedEncoding::Identity;
    };

    let mut br_q: Option<f32> = None;
    let mut gz_q: Option<f32> = None;
    let mut wildcard_q: Option<f32> = None;

    for part in s.split(',') {
        let mut tokens = part.split(';');
        let enc = tokens.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut q = 1.0_f32;
        for param in tokens {
            let p = param.trim();
            if let Some(val_str) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")) {
                if let Ok(parsed) = val_str.trim().parse::<f32>() {
                    q = parsed.clamp(0.0, 1.0);
                } else {
                    q = 0.0;
                }
            }
        }
        match enc.as_str() {
            "br" => br_q = Some(q),
            "gzip" => gz_q = Some(q),
            "*" => wildcard_q = Some(q),
            _ => {}
        }
    }

    let br = br_q.or(wildcard_q).unwrap_or(0.0);
    let gz = gz_q.or(wildcard_q).unwrap_or(0.0);

    if br > 0.0 && br >= gz {
        NegotiatedEncoding::Brotli
    } else if gz > 0.0 {
        NegotiatedEncoding::Gzip
    } else {
        NegotiatedEncoding::Identity
    }
}

/// Check whether the client accepts `gzip` (kept for callers checking gzip specifically).
pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    matches!(
        negotiated_encoding(headers),
        NegotiatedEncoding::Gzip | NegotiatedEncoding::Brotli
    ) && headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.split(',')
                .map(|part| part.split(';').next().unwrap_or("").trim())
                .any(|enc| enc.eq_ignore_ascii_case("gzip") || enc == "*")
        })
}

/// Compute a deterministic weak ETag (`W/"<sha256-16hex>"`) for arbitrary response bytes.
pub fn weak_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hex_full = hex::encode(digest);
    format!("W/\"{}\"", &hex_full[..16])
}

/// RFC 9110 §8.8.3.2 weak comparison for `If-None-Match`.
pub fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    fn normalize(tag: &str) -> &str {
        let t = tag.trim();
        t.strip_prefix("W/")
            .or_else(|| t.strip_prefix("w/"))
            .unwrap_or(t)
    }
    let target = normalize(etag);
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|candidate| {
            let trimmed = candidate.trim();
            trimmed == "*" || normalize(trimmed) == target
        })
}

/// Set `ETag`, `Cache-Control`, and optionally `Vary: Accept-Encoding` headers;
/// returns `Some(304 Not Modified)` when `If-None-Match` matches.
pub fn check_etag_response(
    req_headers: &HeaderMap,
    res_headers: &mut HeaderMap,
    etag: &str,
    cache_control: &'static str,
    add_vary: bool,
) -> Option<Response> {
    if add_vary {
        res_headers.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    res_headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    if let Ok(val) = HeaderValue::from_str(etag) {
        res_headers.insert(ETAG, val);
    }
    if if_none_match_matches(req_headers, etag) {
        return Some((StatusCode::NOT_MODIFIED, res_headers.clone()).into_response());
    }
    None
}

/// Apply `Cache-Control: public, max-age=<secs>` and matching `Expires` header.
pub fn set_cache_headers(headers: &mut HeaderMap, max_age_secs: u64) {
    if let Ok(cc) = HeaderValue::from_str(&format!("public, max-age={max_age_secs}")) {
        headers.insert(CACHE_CONTROL, cc);
    }
    let expires_time = SystemTime::now() + Duration::from_secs(max_age_secs);
    if let Ok(exp) = HeaderValue::from_str(&httpdate::fmt_http_date(expires_time)) {
        headers.insert(EXPIRES, exp);
    }
}

/// Apply `Cache-Control: public, max-age=<secs>, immutable` and matching `Expires` header.
pub fn set_immutable_cache_headers(headers: &mut HeaderMap, max_age_secs: u64) {
    if let Ok(cc) = HeaderValue::from_str(&format!("public, max-age={max_age_secs}, immutable")) {
        headers.insert(CACHE_CONTROL, cc);
    }
    let expires_time = SystemTime::now() + Duration::from_secs(max_age_secs);
    if let Ok(exp) = HeaderValue::from_str(&httpdate::fmt_http_date(expires_time)) {
        headers.insert(EXPIRES, exp);
    }
}

#[derive(Clone, Copy)]
struct HttpCompressPredicate {
    min_size: SizeAbove,
}

impl Default for HttpCompressPredicate {
    fn default() -> Self {
        Self {
            min_size: SizeAbove::new(MIN_COMPRESS_BYTES),
        }
    }
}

impl Predicate for HttpCompressPredicate {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        let status = response.status();
        if status.is_informational()
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED
        {
            return false;
        }
        let headers = response.headers();
        if headers.contains_key(CONTENT_ENCODING) {
            return false;
        }
        if headers
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("attachment"))
        {
            return false;
        }
        if let Some(ct) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
            let mime = ct
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let is_binary = (mime.starts_with("image/") && mime != "image/svg+xml")
                || mime.starts_with("audio/")
                || mime.starts_with("video/")
                || matches!(
                    mime.as_str(),
                    "font/woff"
                        | "font/woff2"
                        | "application/zip"
                        | "application/gzip"
                        | "application/x-gzip"
                        | "application/octet-stream"
                );
            if is_binary {
                return false;
            }
        }
        self.min_size.should_compress(response)
    }
}

async fn set_static_i_cache_headers(mut res: Response) -> Response {
    let status = res.status();
    if status == StatusCode::OK || status == StatusCode::NOT_MODIFIED {
        res.headers_mut()
            .entry(CACHE_CONTROL)
            .or_insert_with(|| HeaderValue::from_static("public, max-age=300, must-revalidate"));
    }
    res
}

/// Mirror `allowCORS()` from `server.mjs`.
pub async fn allow_cors() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET,PUT,OPTIONS"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
    (StatusCode::OK, headers, "OK").into_response()
}

async fn admin_handler(State(state): State<Arc<AppState>>) -> Html<String> {
    let mut output = String::from("<h1>Active rooms</h1>");
    for room in state.rooms.active_summaries().await {
        let game = room
            .game
            .map(|g| format!(" playing {g}"))
            .unwrap_or_default();
        let players = room.players.join(", ");
        output.push_str(&format!(
            "<p><b><a href='{id}'>{id}</a></b>{game}: {players} ({deltas} deltas transmitted)</p>",
            id = room.id,
            deltas = room.delta_id
        ));
    }
    Html(output)
}

/// Build the full Axum router mounted at `config.urlPrefix`.
pub fn build_router(state: Arc<AppState>) -> Router {
    let assets_dir = state.config.root().join("assets");

    let mut router = Router::new()
        .route("/", get(static_routes::root_redirect))
        .route("/fonts.css", get(static_routes::fonts_css))
        .route("/i/fonts/", get(static_routes::fonts_dir_index))
        .route("/i/fonts/symbols.json", get(static_routes::symbols_json))
        .nest(
            "/i",
            Router::new()
                .fallback_service(ServeDir::new(assets_dir))
                .layer(axum::middleware::map_response(set_static_i_cache_headers)),
        )
        .route("/scripts/{name}", get(static_routes::script_handler))
        .route("/edit.js", get(static_routes::edit_js))
        .route("/assetcheck", post(assets::asset_check))
        .route("/asset", put(assets::put_asset))
        .route("/asset/{link}", put(assets::put_asset_from_link))
        .route("/assets/{name}", get(assets::get_asset))
        .route("/dl/{room}", get(state::dl_room))
        .route("/dl/{room}/{state}", get(state::dl_state))
        .route("/dl/{room}/{state}/{variant}", get(state::dl_variant))
        .route(
            "/state/{room}",
            options(allow_cors)
                .get(state::get_state_with_meta)
                .put(state::put_state),
        )
        .route("/state/{room}/false", get(state::get_state_without_meta))
        .route(
            "/setLegacyMode/{room}/{name}/{value}",
            put(state::set_legacy_mode),
        )
        .route("/createTempState/{room}", get(state::create_temp_state_get))
        .route(
            "/createTempState/{room}/{temp_id}",
            put(state::create_temp_state_put),
        )
        .route("/addState/{room}/{id}/{kind}/{name}", put(state::add_state))
        .route(
            "/addState/{room}/{id}/{kind}/{name}/{add_as_variant}",
            put(state::add_state_variant),
        )
        .route(
            "/saveCurrentState/{room}/{mode}/{name}",
            get(state::save_current_state),
        )
        .route(
            "/moveServer/{room}/{return_server}/{return_state}",
            put(state::move_server),
        )
        .route("/share/{room}/{state}", get(api::create_share))
        .route("/s/{link}/{junk}", get(api::download_share))
        .route("/api/library/decks", get(api::get_library_decks))
        .route(
            "/api/library/decks/{library}/{game}/{file}/{deck}",
            get(api::get_library_deck),
        )
        .route("/api/publicLibrary", get(api::get_public_library))
        .route(
            "/api/publicLibrary/stats",
            get(api::get_public_library_stats),
        )
        .route("/api/emojiVariants", get(api::get_emoji_variants))
        .route("/api/widgets", get(api::get_widgets).put(api::put_widgets))
        .route("/api/decksFromLink", post(api::decks_from_link))
        .route(
            "/api/addShareToRoom/{room}/{share}",
            options(allow_cors).get(api::add_share_to_room),
        )
        .route(
            "/api/shareDetails/{share}",
            options(allow_cors).get(api::get_share_details),
        )
        .route("/clientError", put(util::client_error))
        .route("/heapsnapshot", post(util::heapsnapshot))
        .route("/quit", post(util::quit))
        .route("/game/{pl_name}", get(static_routes::game_route_handler))
        .route(
            "/game/{share_id}/{name}",
            get(static_routes::game_share_handler),
        )
        .route(
            "/tutorial/{pl_name}",
            get(static_routes::tutorial_route_handler),
        )
        .route(
            "/game/{share_id}/{name}/{room_in_path}",
            get(static_routes::game_share_with_room_handler),
        )
        .route(
            "/tutorial/{pl_name}/{room_in_path}",
            get(static_routes::tutorial_with_room_handler),
        )
        .route(
            "/library/{folder}/{pl_name}",
            get(static_routes::library_route_handler),
        )
        .fallback(static_routes::static_or_room_fallback);

    if let Some(admin_url) = state.config.admin_url() {
        let normalized = if admin_url.starts_with('/') {
            admin_url
        } else {
            format!("/{admin_url}")
        };
        router = router.route(&normalized, get(admin_handler));
    }

    let compression_layer = CompressionLayer::new()
        .br(true)
        .gzip(true)
        .compress_when(HttpCompressPredicate::default());

    let router = router
        .with_state(state.clone())
        // Per-route limits (1/10/50/500 MiB) are enforced inside handlers with Node-matching 413 messages.
        .layer(DefaultBodyLimit::disable())
        .layer(compression_layer)
        .layer(TraceLayer::new_for_http());

    let prefixed = {
        let prefix = state.config.url_prefix();
        if prefix.is_empty() {
            router
        } else {
            Router::new().nest(&prefix, router)
        }
    };

    // Intercept WebSocket upgrades on any path before route matching (matching Node's ws server).
    prefixed.layer(axum::middleware::from_fn_with_state(
        state,
        ws::ws_upgrade_middleware,
    ))
}
