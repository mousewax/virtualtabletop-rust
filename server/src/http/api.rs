use std::sync::Arc;
use std::sync::LazyLock;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_TYPE};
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

/// `GET /api/library/decks`
pub async fn get_library_decks(State(state): State<Arc<AppState>>) -> Response {
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        state_clone
            .public_library
            .get_deck_index(&state_clone.config, &state_clone.statistics)
    })
    .await;

    match result {
        Ok(index) => match serde_json::to_vec(&index) {
            Ok(bytes) => json_response(bytes),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        },
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/library/decks/{library}/{game}/{file}/{deck}`
pub async fn get_library_deck(
    State(state): State<Arc<AppState>>,
    AxumPath((library, game, file, deck)): AxumPath<(String, String, String, String)>,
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
            Ok(bytes) => json_response(bytes),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        },
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/emojiVariants`
pub async fn get_emoji_variants(State(state): State<Arc<AppState>>) -> Response {
    match serde_json::to_vec(&state.emoji_variants) {
        Ok(bytes) => json_response(bytes),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

/// `GET /api/widgets`
pub async fn get_widgets(State(state): State<Arc<AppState>>) -> Response {
    let bytes = {
        let guard = state.custom_widgets.read();
        serde_json::to_vec(&*guard)
    };
    match bytes {
        Ok(b) => json_response(b),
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
    let serialized = {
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
        serde_json::to_vec_pretty(&*guard)?
    };
    let path = state.config.root().join("assets/widgets.json");
    write_file_atomic(&path, &serialized)?;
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
