use std::sync::Arc;
use std::sync::LazyLock;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_ENCODING, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rand::Rng;
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::app::AppState;
use crate::error::AppError;
use crate::file_writer::write_file_atomic;
use crate::http::state::send_download_response;
use crate::http::{check_etag_response, negotiated_encoding, weak_etag, NegotiatedEncoding};
use crate::importers;
use crate::room::actor::RoomCommand;
use crate::updater;

const WIDGETS_PUT_LIMIT: u64 = 10 * 1024 * 1024;
const DECKS_LINK_LIMIT: u64 = 1024 * 1024;

static PL_SHARE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^PL:([a-z-]+):([a-z-]+)$").expect("valid PL share regex"));

fn random_share_id() -> String {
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

/// `GET /api/publicLibrary` — static content-hashed Public Library catalog (no volatile stats).
pub async fn get_public_library(
    State(state): State<Arc<AppState>>,
    req_headers: HeaderMap,
) -> Response {
    let catalog = if let Some(cached) = state.public_library.try_get_static_catalog() {
        cached
    } else {
        let state_clone = state.clone();
        match tokio::task::spawn_blocking(move || {
            state_clone
                .public_library
                .get_static_catalog(&state_clone.config)
        })
        .await
        {
            Ok(c) => c,
            Err(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
                    .into_response();
            }
        }
    };

    let etag = format!("W/\"{}\"", catalog.pl_hash);
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) =
        check_etag_response(&req_headers, &mut res_headers, &etag, "no-cache", true)
    {
        return not_mod;
    }

    match negotiated_encoding(&req_headers) {
        NegotiatedEncoding::Brotli => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
            (StatusCode::OK, res_headers, catalog.json_br.clone()).into_response()
        }
        NegotiatedEncoding::Gzip => {
            res_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            (StatusCode::OK, res_headers, catalog.json_gz.clone()).into_response()
        }
        NegotiatedEncoding::Identity => {
            (StatusCode::OK, res_headers, catalog.json.clone()).into_response()
        }
    }
}

/// `GET /api/publicLibrary/stats` — sparse volatile `stars` and `timePlayed` keyed by `publicLibrary` path.
pub async fn get_public_library_stats(
    State(state): State<Arc<AppState>>,
    req_headers: HeaderMap,
) -> Response {
    let cur_version = state.statistics.version();
    let cur_etag = format!("W/\"plstats-{cur_version}\"");
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) =
        check_etag_response(&req_headers, &mut res_headers, &cur_etag, "no-cache", true)
    {
        return not_mod;
    }

    let (version, stats) = state.statistics.sparse_stats();
    let etag = format!("W/\"plstats-{version}\"");
    if version != cur_version {
        if let Some(not_mod) =
            check_etag_response(&req_headers, &mut res_headers, &etag, "no-cache", true)
        {
            return not_mod;
        }
    }
    let payload = json!({
        "statsVersion": version,
        "stats": stats,
    });
    match serde_json::to_vec(&payload) {
        Ok(bytes) => (StatusCode::OK, res_headers, bytes).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/library/decks`
pub async fn get_library_decks(
    State(state): State<Arc<AppState>>,
    req_headers: HeaderMap,
) -> Response {
    let etag = format!(
        "W/\"decks-{}-{}\"",
        state.public_library.decks_cache_version(),
        state.statistics.version()
    );
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) =
        check_etag_response(&req_headers, &mut res_headers, &etag, "no-cache", true)
    {
        return not_mod;
    }

    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        state_clone
            .public_library
            .get_deck_index(&state_clone.config, &state_clone.statistics)
    })
    .await;

    match result {
        Ok(index) => match serde_json::to_vec(&index) {
            Ok(bytes) => (StatusCode::OK, res_headers, bytes).into_response(),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        },
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/library/decks/{library}/{game}/{file}/{deck}`
pub async fn get_library_deck(
    State(state): State<Arc<AppState>>,
    AxumPath((library, game, file, deck)): AxumPath<(String, String, String, String)>,
    req_headers: HeaderMap,
) -> Response {
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        state_clone
            .public_library
            .get_deck(&state_clone.config, &library, &game, &file, &deck)
    })
    .await;

    match result {
        Ok(Some(value)) => match serde_json::to_vec(&value) {
            Ok(bytes) => json_etag_response(&req_headers, bytes),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        },
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/emojiVariants`
pub async fn get_emoji_variants(
    State(state): State<Arc<AppState>>,
    req_headers: HeaderMap,
) -> Response {
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) = check_etag_response(
        &req_headers,
        &mut res_headers,
        &state.emoji_variants_etag,
        "no-cache",
        true,
    ) {
        return not_mod;
    }
    match serde_json::to_vec(&state.emoji_variants) {
        Ok(bytes) => (StatusCode::OK, res_headers, bytes).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/widgets`
pub async fn get_widgets(State(state): State<Arc<AppState>>, req_headers: HeaderMap) -> Response {
    let etag = state.custom_widgets_etag.read().clone();
    let mut res_headers = HeaderMap::new();
    res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) =
        check_etag_response(&req_headers, &mut res_headers, &etag, "no-cache", true)
    {
        return not_mod;
    }
    let bytes = {
        let guard = state.custom_widgets.read();
        serde_json::to_vec(&*guard)
    };
    match bytes {
        Ok(b) => (StatusCode::OK, res_headers, b).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `PUT /api/widgets`
pub async fn put_widgets(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, AppError> {
    if !state.config.get_bool_strict_js("allowPublicLibraryEdits") {
        return Ok((StatusCode::FORBIDDEN, "Public library edits are disabled.").into_response());
    }
    if body.len() as u64 > WIDGETS_PUT_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            WIDGETS_PUT_LIMIT,
        ));
    }

    let data: Value =
        serde_json::from_slice(&body).map_err(|_| AppError::user(400, "Invalid JSON"))?;
    let (serialized, new_etag) = {
        let mut guard = state.custom_widgets.write();
        if let Some(obj) = data.as_object() {
            let widgets = obj
                .get("widgets")
                .filter(|v| v.is_array())
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let groups = obj
                .get("groups")
                .filter(|v| v.is_array())
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            *guard = json!({ "widgets": widgets, "groups": groups });
        }
        let compact = serde_json::to_vec(&*guard)?;
        let etag = weak_etag(&compact);
        (serde_json::to_vec_pretty(&*guard)?, etag)
    };
    let path = state.config.root().join("assets/widgets.json");
    write_file_atomic(&path, &serialized)?;
    *state.custom_widgets_etag.write() = new_etag;
    Ok((StatusCode::OK, "OK").into_response())
}

/// `POST /api/decksFromLink` — TTS-only deck extractor (with strict SSRF allowlist).
pub async fn decks_from_link(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, AppError> {
    if body.len() as u64 > DECKS_LINK_LIMIT {
        return Err(AppError::too_large(
            Some(body.len() as u64),
            DECKS_LINK_LIMIT,
        ));
    }

    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(link) = parsed
        .get("link")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
    else {
        return Err(AppError::user(400, "Please provide a link."));
    };

    if importers::tts::is_tts_link(link).is_none() {
        return Err(AppError::user(
            400,
            "Please enter a Tabletop Simulator Steam Workshop link (…/filedetails/?id=…).",
        ));
    }

    let states = importers::read_states_from_link(link, false, &state.config, &state.http_client)
        .await
        .map_err(|_| {
            AppError::user(404, "Unable to load and convert the game behind that link.")
        })?;

    let mut decks = Vec::new();
    for (state_id, variants_val) in states {
        let variant_list: Vec<Value> = match variants_val {
            Value::Array(arr) => arr,
            Value::Object(obj) => obj.into_values().collect(),
            _ => continue,
        };
        let total = variant_list.len();
        for (v_idx, raw_variant) in variant_list.into_iter().enumerate() {
            let Some(mut variant) = raw_variant.as_object().cloned() else {
                continue;
            };
            if !variant.contains_key("_meta") {
                continue;
            }
            if updater::update_file(&mut variant).is_err() {
                continue;
            }
            let source = if total > 1 {
                format!("{state_id} #{}", v_idx + 1)
            } else {
                state_id.clone()
            };

            let mut deck_entries: Vec<(String, Map<String, Value>)> = Vec::new();
            let mut card_counts: std::collections::HashMap<
                String,
                std::collections::HashMap<String, u64>,
            > = std::collections::HashMap::new();

            for (wid, w_val) in &variant {
                if wid == "_meta" {
                    continue;
                }
                let Some(w_obj) = w_val.as_object() else {
                    continue;
                };
                match w_obj.get("type").and_then(Value::as_str) {
                    Some("deck") => deck_entries.push((wid.clone(), w_obj.clone())),
                    Some("card") => {
                        if let (Some(deck_id), Some(card_type)) = (
                            w_obj.get("deck").and_then(Value::as_str),
                            w_obj.get("cardType").and_then(Value::as_str),
                        ) {
                            *card_counts
                                .entry(deck_id.to_string())
                                .or_default()
                                .entry(card_type.to_string())
                                .or_insert(0) += 1;
                        }
                    }
                    _ => {}
                }
            }

            for (deck_id, mut deck_obj) in deck_entries {
                let mut filtered_counts = Map::new();
                if let (Some(raw_c), Some(card_types)) = (
                    card_counts.get(&deck_id),
                    deck_obj.get("cardTypes").and_then(Value::as_object),
                ) {
                    for (ct, cnt) in raw_c {
                        if card_types.contains_key(ct) {
                            filtered_counts.insert(ct.clone(), Value::from(*cnt));
                        }
                    }
                }
                deck_obj.insert("id".to_string(), Value::String(deck_id));
                decks.push(json!({
                    "deck": deck_obj,
                    "cardCounts": filtered_counts,
                    "source": source
                }));
            }
        }
    }

    Ok(json_response(serde_json::to_vec(&decks)?))
}

/// `GET /share/{room}/{state}`
pub async fn create_share(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, state_id)): AxumPath<(String, String)>,
) -> Result<Response, AppError> {
    let target = format!("/dl/{room_id}/{state_id}");
    let prefix = state.config.url_prefix();

    if let Some(existing) = state.shared_links.find_by_target(&target) {
        let game_link = existing
            .strip_prefix("/s/")
            .map(|rest| format!("{prefix}/game/{rest}"))
            .unwrap_or(existing);
        return Ok((StatusCode::OK, game_link).into_response());
    }

    if let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await {
        let (reply_tx, reply_rx) = oneshot::channel();
        if handle
            .tx
            .send(RoomCommand::WriteToFilesystem { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    let share_id = random_share_id();
    let new_link = format!("/s/{share_id}");
    state.shared_links.insert_and_persist(new_link, target)?;
    Ok((StatusCode::OK, format!("{prefix}/game/{share_id}")).into_response())
}

/// `GET /s/{link}/{junk}`
pub async fn download_share(
    State(state): State<Arc<AppState>>,
    AxumPath((link, _junk)): AxumPath<(String, String)>,
) -> Result<Response, AppError> {
    let Some(target) = state.shared_links.get(&format!("/s/{link}")) else {
        return Ok((StatusCode::NOT_FOUND, "Invalid share.").into_response());
    };
    let mut tokens = target.split('/');
    let _ = tokens.next();
    let _ = tokens.next();
    let (Some(room_id), Some(state_id)) = (tokens.next(), tokens.next()) else {
        return Ok((StatusCode::NOT_FOUND, "Invalid share.").into_response());
    };
    send_download_response(state, room_id, Some(state_id), None).await
}

/// `GET /api/addShareToRoom/{room}/{share}`
pub async fn add_share_to_room(
    State(state): State<Arc<AppState>>,
    AxumPath((room_id, share_id)): AxumPath<(String, String)>,
) -> Result<Response, AppError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));

    let is_pl = PL_SHARE_RE.is_match(&share_id);
    if !is_pl && state.shared_links.get(&format!("/s/{share_id}")).is_none() {
        return Ok((StatusCode::NOT_FOUND, headers).into_response());
    }

    let Some(handle) = state.rooms.ensure_room(&room_id, state.clone()).await else {
        return Ok((StatusCode::NOT_FOUND, headers, "Invalid room.").into_response());
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(RoomCommand::AddShare {
            share_id,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            headers,
            "Internal Server Error",
        )
            .into_response());
    }
    match reply_rx.await {
        Ok(Ok(new_id)) => Ok((StatusCode::OK, headers, new_id).into_response()),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            headers,
            "Internal Server Error",
        )
            .into_response()),
    }
}

/// Look up share metadata for either a `PL:<cat>:<slug>` game or a saved `/s/<id>` share.
pub fn lookup_share_details(state: &AppState, share_id: &str) -> Option<Value> {
    if PL_SHARE_RE.is_match(share_id) {
        return state
            .public_library
            .find_game_by_pl_id(&state.config, &state.statistics, share_id)
            .map(|(_, val)| val);
    }

    let target = state.shared_links.get(&format!("/s/{share_id}"))?;
    let mut tokens = target.split('/');
    let _empty = tokens.next()?;
    let _dl = tokens.next()?;
    let room_id = tokens.next()?;
    let state_id = tokens.next()?;

    let room_path = state
        .config
        .directory("save")
        .join("rooms")
        .join(format!("{room_id}.json"));
    let raw = std::fs::read(room_path).ok()?;
    let room: Value = serde_json::from_slice(&raw).ok()?;
    room.get("_meta")?.get("states")?.get(state_id).cloned()
}

/// `GET /api/shareDetails/{share}`
pub async fn get_share_details(
    State(state): State<Arc<AppState>>,
    AxumPath(share_id): AxumPath<String>,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let details = if PL_SHARE_RE.is_match(&share_id) {
        state
            .public_library
            .find_game_by_pl_id(&state.config, &state.statistics, &share_id)
            .map(|(_, val)| val)
    } else if let Some(target) = state.shared_links.get(&format!("/s/{share_id}")) {
        let mut tokens = target.split('/');
        let _ = tokens.next();
        let _ = tokens.next();
        if let (Some(room_id), Some(state_id)) = (tokens.next(), tokens.next()) {
            if let Some(handle) = state.rooms.ensure_room(room_id, state.clone()).await {
                let (reply_tx, reply_rx) = oneshot::channel();
                if handle
                    .tx
                    .send(RoomCommand::GetStateDetails {
                        state_id: state_id.to_string(),
                        reply: reply_tx,
                    })
                    .await
                    .is_ok()
                {
                    reply_rx.await.ok().flatten()
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let Some(details) = details else {
        return (StatusCode::OK, headers, "null").into_response();
    };

    let mut out = details.as_object().cloned().unwrap_or_default();
    out.insert(
        "emptyRoomID".to_string(),
        Value::String(state.empty_room_id()),
    );
    match serde_json::to_vec(&Value::Object(out)) {
        Ok(bytes) => (StatusCode::OK, headers, bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, headers, "Invalid share.").into_response(),
    }
}

fn json_response(bytes: Vec<u8>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    (StatusCode::OK, headers, bytes).into_response()
}

fn json_etag_response(req_headers: &HeaderMap, bytes: Vec<u8>) -> Response {
    let etag = weak_etag(&bytes);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(not_mod) = check_etag_response(req_headers, &mut headers, &etag, "no-cache", true) {
        return not_mod;
    }
    (StatusCode::OK, headers, bytes).into_response()
}
