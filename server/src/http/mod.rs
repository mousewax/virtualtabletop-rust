pub mod api;
pub mod assets;
pub mod state;
pub mod static_routes;
pub mod util;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CACHE_CONTROL, EXPIRES,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, options, post, put};
use axum::Router;
use std::time::{Duration, SystemTime};
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::app::AppState;
use crate::ws;

/// Check whether the client sent `Accept-Encoding` containing the `gzip` token.
pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(val) = headers.get(axum::http::header::ACCEPT_ENCODING) else {
        return false;
    };
    let Ok(s) = val.to_str() else {
        return false;
    };
    s.split(',')
        .map(|part| part.split(';').next().unwrap_or("").trim())
        .any(|enc| enc.eq_ignore_ascii_case("gzip"))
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
        .nest_service("/i", ServeDir::new(assets_dir))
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

    let router = router
        .with_state(state.clone())
        // Per-route limits (1/10/50/500 MiB) are enforced inside handlers with Node-matching 413 messages.
        .layer(DefaultBodyLimit::disable())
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
