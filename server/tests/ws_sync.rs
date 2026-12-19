use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tower::ServiceExt;

use vtt_server::app::AppState;
use vtt_server::config::Config;
use vtt_server::create_app;

static BOOTSTRAP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

type WsClient = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn repo_root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
}

async fn spawn_server() -> (u16, Arc<AppState>, axum::Router, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = {
        let _g = BOOTSTRAP_LOCK.lock().expect("lock");
        Config::load_with_save_dir(repo_root(), Some(0), Some(tmp.path().to_path_buf()))
            .expect("config")
    };
    let state = AppState::initialize(config).expect("init state");
    let router = create_app(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let app_for_serve = router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_serve).await;
    });
    (port, state, router, tmp)
}

async fn connect_ws(port: u16, path: &str) -> WsClient {
    let url = format!("ws://127.0.0.1:{port}{path}");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");
    ws
}

async fn send_msg(ws: &mut WsClient, func: &str, args: Value) {
    let text = serde_json::to_string(&json!({ "func": func, "args": args })).expect("json");
    ws.send(Message::Text(text.into())).await.expect("ws send");
}

async fn recv_msg(ws: &mut WsClient) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("ws recv timeout")
        .expect("ws stream ended")
        .expect("ws frame error");
    match frame {
        Message::Text(t) => serde_json::from_str(&t).expect("parse ws json"),
        other => panic!("expected text frame, got {other:?}"),
    }
}

async fn recv_until(ws: &mut WsClient, target_func: &str) -> Value {
    for _ in 0..32 {
        let msg = recv_msg(ws).await;
        if msg["func"] == target_func {
            return msg;
        }
    }
    panic!("did not receive '{target_func}' within 32 messages");
}

async fn join_room(
    port: u16,
    path: &str,
    room_id: &str,
    player_name: &str,
) -> (WsClient, u64, Value) {
    let mut ws = connect_ws(port, path).await;
    let start = recv_msg(&mut ws).await;
    assert_eq!(start["func"], "serverStart");
    assert!(start["args"].as_u64().is_some());

    send_msg(
        &mut ws,
        "room",
        json!({ "roomID": room_id, "playerName": player_name }),
    )
    .await;
    let sid_msg = recv_until(&mut ws, "sessionID").await;
    let sid = sid_msg["args"].as_u64().expect("sessionID u64");
    let state_msg = recv_until(&mut ws, "state").await;
    (ws, sid, state_msg)
}

#[tokio::test]
async fn any_path_upgrade_handshake_and_delta_sync() {
    let (port, _state, router, tmp) = spawn_server().await;

    let (mut alice, alice_sid, _) = join_room(port, "/", "syncroom", "Alice").await;
    let (mut bob, bob_sid, _) = join_room(port, "/game/some/nested/path", "syncroom", "Bob").await;
    assert_ne!(alice_sid, bob_sid);

    // Alice creates a widget with deltaSendId and gets deltaConfirm while Bob receives delta.
    send_msg(
        &mut alice,
        "delta",
        json!({
            "id": 0,
            "deltaSendId": "c1",
            "s": { "w1": { "id": "w1", "x": 100, "y": 200, "label": "hi" } }
        }),
    )
    .await;

    let confirm = recv_until(&mut alice, "deltaConfirm").await;
    assert_eq!(confirm["args"]["id"], "c1");

    let bob_delta = recv_until(&mut bob, "delta").await;
    assert_eq!(bob_delta["args"]["s"]["w1"]["x"], 100);
    assert!(bob_delta["args"].get("deltaSendId").is_none());
    let server_delta_id = bob_delta["args"]["id"].as_u64().unwrap();
    assert_eq!(server_delta_id, 1);

    // Verify HTTP GET /state/{room} reflects live actor state.
    let res = router
        .oneshot(Request::get("/state/syncroom").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let http_state: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(http_state["w1"]["x"], 100);

    // Disconnect both players -> non-empty room must be persisted to disk.
    let _ = alice.close(None).await;
    let _ = bob.close(None).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let saved_path = tmp.path().join("rooms/syncroom.json");
    assert!(saved_path.exists(), "expected non-empty room to persist");
    let saved: Value = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
    assert_eq!(saved["w1"]["label"], "hi");
    // PL:* states must be stripped on disk.
    assert!(saved["_meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .all(|k| !k.starts_with("PL:")));
}

#[tokio::test]
async fn conflict_detection_resync_and_drop_shadow_cleanup() {
    let (port, _state, _router, _tmp) = spawn_server().await;
    let (mut alice, _, _) = join_room(port, "/", "conflict", "Alice").await;
    let (mut bob, _, _) = join_room(port, "/", "conflict", "Bob").await;

    // Alice creates widget w1 and a drop shadow owned by Bob.
    send_msg(
        &mut alice,
        "delta",
        json!({
            "id": 0,
            "s": {
                "w1": { "id": "w1", "x": 10, "dropShadowWidget": "sh1" },
                "sh1": { "id": "sh1", "dropShadowOwner": "Bob", "clonedFrom": "w1" }
            }
        }),
    )
    .await;
    let _ = recv_until(&mut bob, "delta").await; // Bob now knows latestDeltaID = 1

    // Alice moves w1 to x = 50 (deltaID = 2).
    send_msg(
        &mut alice,
        "delta",
        json!({ "id": 1, "s": { "w1": { "x": 50 } } }),
    )
    .await;
    let bob_seen = recv_until(&mut bob, "delta").await;
    assert_eq!(bob_seen["args"]["id"], 2);

    // Bob submits a stale delta (id: 1) touching w1.x -> triggers conflict + shadow cleanup!
    send_msg(
        &mut bob,
        "delta",
        json!({ "id": 1, "s": { "w1": { "x": 99 } } }),
    )
    .await;

    let resync = recv_until(&mut bob, "state").await;
    assert_eq!(resync["args"]["w1"]["x"], 50);
    assert!(resync["args"].get("sh1").is_none());
    assert!(resync["args"]["w1"].get("dropShadowWidget").is_none());

    // Before `confirm`, Bob's deltas must be ignored.
    send_msg(
        &mut bob,
        "delta",
        json!({ "id": 99, "s": { "ignored": { "id": "ignored" } } }),
    )
    .await;
    send_msg(&mut bob, "confirm", Value::Null).await;
    send_msg(
        &mut bob,
        "delta",
        json!({ "id": 99, "s": { "accepted": { "id": "accepted" } } }),
    )
    .await;
    let alice_after = recv_until(&mut alice, "delta").await;
    // Alice first sees the shadow cleanup delta, then the accepted delta (never `ignored`).
    if alice_after["args"]["s"].get("accepted").is_none() {
        let next = recv_until(&mut alice, "delta").await;
        assert!(next["args"]["s"].get("accepted").is_some());
        assert!(next["args"]["s"].get("ignored").is_none());
    }
}

#[tokio::test]
async fn concurrent_multi_client_edits_have_no_races_or_deadlocks() {
    let (port, _state, router, _tmp) = spawn_server().await;
    let clients = 10usize;
    let edits_per_client = 10usize;

    let mut handles = Vec::new();
    for c in 0..clients {
        handles.push(tokio::spawn(async move {
            let (mut ws, _, _) = join_room(port, "/", "stress", &format!("P{c}")).await;
            for i in 0..edits_per_client {
                let wid = format!("w-{c}-{i}");
                send_msg(
                    &mut ws,
                    "delta",
                    json!({ "id": 9999, "deltaSendId": i + 1, "s": { wid.clone(): { "id": wid, "v": i } } }),
                )
                .await;
            }
            let mut confirmed = 0usize;
            while confirmed < edits_per_client {
                let msg = recv_msg(&mut ws).await;
                if msg["func"] == "deltaConfirm" {
                    confirmed += 1;
                }
            }
            ws
        }));
    }

    let mut open_clients = Vec::new();
    for h in handles {
        open_clients.push(h.await.expect("client task"));
    }

    let res = router
        .oneshot(
            Request::get("/state/stress/false")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let state: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(state.as_object().unwrap().len(), clients * edits_per_client);

    for mut ws in open_clients {
        let _ = ws.close(None).await;
    }
}

#[tokio::test]
async fn input_sessions_rename_audio_http_put_and_invalid_json() {
    let (port, _state, router, _tmp) = spawn_server().await;
    let (mut alice, alice_sid, _) = join_room(port, "/", "featroom", "Alice").await;
    let (mut bob, _, _) = join_room(port, "/", "featroom", "Bob").await;

    // Input request/result flow.
    send_msg(
        &mut alice,
        "requestInput",
        json!({
            "sessionID": "inp1",
            "widgetID": "btn1",
            "overlay": { "fields": [] },
            "variables": {},
            "collections": {},
            "targets": ["Bob"]
        }),
    )
    .await;
    let show = recv_until(&mut bob, "showInput").await;
    assert_eq!(show["args"]["sessionID"], "inp1");

    send_msg(
        &mut bob,
        "inputResult",
        json!({ "sessionID": "inp1", "cancelled": false, "variables": { "x": 42 }, "collections": {} }),
    )
    .await;
    let result = recv_until(&mut alice, "inputResult").await;
    assert_eq!(result["args"]["player"], "Bob");
    assert_eq!(result["args"]["variables"]["x"], 42);

    // Rename Alice -> Alicia with widget update.
    send_msg(
        &mut alice,
        "delta",
        json!({ "id": 0, "s": { "seat1": { "id": "seat1", "player": "Alice" } } }),
    )
    .await;
    let _ = recv_until(&mut bob, "delta").await;

    send_msg(
        &mut alice,
        "rename",
        json!({ "oldName": "Alice", "newName": "Alicia", "updateWidgets": true, "sessionID": alice_sid }),
    )
    .await;
    let renamed = recv_until(&mut alice, "rename").await;
    assert_eq!(renamed["args"], "Alicia");
    let rename_delta = recv_until(&mut bob, "delta").await;
    assert_eq!(rename_delta["args"]["s"]["seat1"]["player"], "Alicia");

    // Targeted audio only reaches Alicia.
    send_msg(
        &mut bob,
        "audio",
        json!({ "players": ["Alicia"], "source": "click.wav" }),
    )
    .await;
    let audio = recv_until(&mut alice, "audio").await;
    assert_eq!(audio["args"]["source"], "click.wav");

    // PUT /state/{room} updates active room and broadcasts state.
    let put_res = router
        .clone()
        .oneshot(
            Request::put("/state/featroom")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"_meta":{"version":24},"newW":{"id":"newW"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let updated_state = recv_until(&mut alice, "state").await;
    assert_eq!(updated_state["args"]["newW"]["id"], "newW");
    let _bob_put_state = recv_until(&mut bob, "state").await;

    // PUT /setLegacyMode/{room}/{name}/{value}
    let leg_res = router
        .oneshot(
            Request::put("/setLegacyMode/featroom/disableHolderImageWidget/true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(leg_res.status(), StatusCode::OK);
    let leg_state = recv_until(&mut bob, "state").await;
    assert_eq!(
        leg_state["args"]["_meta"]["gameSettings"]["legacyModes"]["disableHolderImageWidget"],
        true
    );

    // Malformed JSON triggers internal_error + close.
    let mut bad = connect_ws(port, "/").await;
    let _ = recv_msg(&mut bad).await; // serverStart
    bad.send(Message::Text("{not json".into())).await.unwrap();
    let err_msg = recv_msg(&mut bad).await;
    assert_eq!(err_msg["func"], "internal_error");
    assert_eq!(err_msg["args"], "unknown");
}

#[tokio::test]
async fn empty_room_file_is_removed_on_last_player_leave() {
    let (port, _state, _router, tmp) = spawn_server().await;
    let room_file = tmp.path().join("rooms/ephemeral.json");
    fs::create_dir_all(tmp.path().join("rooms")).unwrap();
    fs::write(
        &room_file,
        r#"{"_meta":{"version":24,"metaVersion":2,"players":{},"states":{},"starred":{}}}"#,
    )
    .unwrap();

    let (mut ws, _, _) = join_room(port, "/", "ephemeral", "Guest123").await;
    let _ = ws.close(None).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !room_file.exists(),
        "empty room file should be deleted on unload"
    );
}

#[tokio::test]
async fn pl_split_capability_mixed_room_and_star_delta() {
    let (port, _state, router, _tmp) = spawn_server().await;

    // 1. Legacy client joins WITHOUT capabilities.
    let mut legacy = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut legacy).await["func"], "serverStart");
    send_msg(
        &mut legacy,
        "room",
        json!({ "roomID": "plroom", "playerName": "Legacy" }),
    )
    .await;
    let mut legacy_saw_caps = false;
    let mut legacy_meta = Value::Null;
    let mut legacy_state = Value::Null;
    for _ in 0..8 {
        let msg = recv_msg(&mut legacy).await;
        match msg["func"].as_str() {
            Some("serverCaps") => legacy_saw_caps = true,
            Some("meta") => legacy_meta = msg["args"].clone(),
            Some("state") => {
                legacy_state = msg["args"].clone();
                break;
            }
            _ => {}
        }
    }
    assert!(
        !legacy_saw_caps,
        "legacy client must not receive serverCaps"
    );
    let legacy_pl_count = legacy_meta["meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with("PL:"))
        .count();
    assert!(legacy_pl_count > 0, "legacy meta must include PL:* entries");
    assert!(legacy_meta.get("plHash").is_none());
    let legacy_state_pl_count = legacy_state["_meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with("PL:"))
        .count();
    assert_eq!(legacy_state_pl_count, legacy_pl_count);

    // 2. Capable client joins WITH plSplit: 1 into the same room.
    let mut modern = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut modern).await["func"], "serverStart");
    send_msg(
        &mut modern,
        "room",
        json!({
            "roomID": "plroom",
            "playerName": "Modern",
            "capabilities": { "plSplit": 1 }
        }),
    )
    .await;
    let caps_msg = recv_until(&mut modern, "serverCaps").await;
    assert_eq!(caps_msg["args"]["plSplit"], 1);
    let modern_meta = recv_until(&mut modern, "meta").await["args"].clone();
    let modern_state = recv_until(&mut modern, "state").await["args"].clone();

    let pl_hash = modern_meta["plHash"].as_str().expect("plHash string");
    assert_eq!(pl_hash.len(), 16);
    assert!(modern_meta["plStatsVersion"].as_u64().is_some());
    assert!(modern_meta["meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .all(|k| !k.starts_with("PL:")));
    assert!(modern_state["_meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .all(|k| !k.starts_with("PL:")));
    assert_eq!(modern_state["_meta"]["plHash"], pl_hash);

    // Legacy client receives full meta on Modern's join too.
    let legacy_join_meta = recv_until(&mut legacy, "meta").await["args"].clone();
    assert!(legacy_join_meta["meta"]["states"]
        .as_object()
        .unwrap()
        .keys()
        .any(|k| k.starts_with("PL:")));

    // 3. HTTP /api/publicLibrary returns matching plHash, gzip/br, and 304 on If-None-Match.
    let pl_res = router
        .clone()
        .oneshot(
            Request::get("/api/publicLibrary")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pl_res.status(), StatusCode::OK);
    assert_eq!(
        pl_res.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert_eq!(
        pl_res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-cache"
    );
    let pl_etag = pl_res
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(pl_etag, format!("W/\"{pl_hash}\""));

    let pl_304 = router
        .clone()
        .oneshot(
            Request::get("/api/publicLibrary")
                .header(header::IF_NONE_MATCH, &pl_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pl_304.status(), StatusCode::NOT_MODIFIED);

    // 4. toggleStateStar sends plStats delta ONLY to modern client and bumps statsVersion.
    let first_pl_path = legacy_meta["meta"]["states"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.starts_with("PL:"))
        .unwrap()
        .1["publicLibrary"]
        .as_str()
        .unwrap()
        .to_string();
    let prev_stats_ver = modern_meta["plStatsVersion"].as_u64().unwrap();
    send_msg(&mut modern, "toggleStateStar", json!(first_pl_path)).await;

    let pl_stats_msg = recv_until(&mut modern, "plStats").await;
    let new_stats_ver = pl_stats_msg["args"]["statsVersion"].as_u64().unwrap();
    assert_eq!(new_stats_ver, prev_stats_ver + 1);
    assert_eq!(pl_stats_msg["args"]["delta"][&first_pl_path][0], 1);

    let modern_star_meta = recv_until(&mut modern, "meta").await["args"].clone();
    assert_eq!(modern_star_meta["plStatsVersion"], new_stats_ver);
    assert_eq!(modern_star_meta["meta"]["starred"][&first_pl_path], 1);

    // Legacy client receives full meta directly (no plStats message).
    let legacy_next = recv_msg(&mut legacy).await;
    assert_eq!(legacy_next["func"], "meta");
    assert_eq!(legacy_next["args"]["meta"]["starred"][&first_pl_path], 1);

    // 5. /api/publicLibrary/stats returns sparse updated entry and 304 on matching ETag.
    let stats_res = router
        .clone()
        .oneshot(
            Request::get("/api/publicLibrary/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_res.status(), StatusCode::OK);
    let stats_etag = stats_res
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let stats_body: Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stats_body["statsVersion"], new_stats_ver);
    assert_eq!(stats_body["stats"][&first_pl_path][0], 1);

    let stats_304 = router
        .oneshot(
            Request::get("/api/publicLibrary/stats")
                .header(header::IF_NONE_MATCH, &stats_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_304.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn pl_mutation_paths_invalidate_hash() {
    use std::os::unix::fs::symlink;

    let tmp_root = tempfile::tempdir().expect("tmp root");
    let root = tmp_root.path();
    let src = repo_root();
    for entry in ["client", "assets", "node_modules", "validator"] {
        symlink(src.join(entry), root.join(entry)).expect("symlink");
    }
    fs::create_dir_all(root.join("library/games/SeedGame")).unwrap();
    fs::create_dir_all(root.join("library/tutorials")).unwrap();
    fs::create_dir_all(root.join("save/rooms")).unwrap();
    fs::copy(
        src.join("config.template.json"),
        root.join("config.template.json"),
    )
    .unwrap();
    fs::write(
        root.join("config.json"),
        r#"{
          "serverName": "Test",
          "port": 0,
          "allowPublicLibraryEdits": true,
          "directories": { "library": "library", "save": "save", "assets": "save/assets" },
          "libraries": { "Games": "games", "Tutorials": "tutorials" }
        }"#,
    )
    .unwrap();
    fs::write(
        root.join("library/games/SeedGame/0.json"),
        r#"{"_meta":{"version":24,"info":{"name":"SeedGame","variant":"v0","players":"2"}},"w1":{"id":"w1","x":1}}"#,
    )
    .unwrap();

    let config = Config::load_with_save_dir(root.to_path_buf(), Some(0), Some(root.join("save")))
        .expect("config");
    let state = AppState::initialize(config).expect("init state");
    let router = create_app(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let serve_app = router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });

    let mut ws = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut ws).await["func"], "serverStart");
    send_msg(
        &mut ws,
        "room",
        json!({ "roomID": "pledit", "playerName": "Editor", "capabilities": { "plSplit": 1 } }),
    )
    .await;
    let initial_meta = recv_until(&mut ws, "meta").await["args"].clone();
    let mut last_hash = initial_meta["plHash"].as_str().unwrap().to_string();

    async fn wait_new_hash(ws: &mut WsClient, prev: &str, label: &str) -> String {
        for _ in 0..12 {
            let msg = recv_msg(ws).await;
            if msg["func"] == "meta" {
                let h = msg["args"]["plHash"].as_str().unwrap_or("");
                if h != prev {
                    return h.to_string();
                }
            }
        }
        panic!("plHash did not change after {label} (stayed {prev})");
    }

    // 1. editState on PL:*
    send_msg(
        &mut ws,
        "editState",
        json!({
            "id": "PL:games:SeedGame",
            "meta": { "name": "SeedGame", "description": "edited-1" },
            "variantInput": { "0": { "variant": "v0" } },
            "variantOperationQueue": []
        }),
    )
    .await;
    last_hash = wait_new_hash(&mut ws, &last_hash, "editState").await;

    // 2. Load PL:* and saveCurrentState (activeVariant) — validates archives.rs:809 fix!
    send_msg(
        &mut ws,
        "loadState",
        json!({ "stateID": "PL:games:SeedGame", "variantID": 0 }),
    )
    .await;
    let _ = recv_until(&mut ws, "state").await;
    // Trigger an edit in room so saveCurrentState writes modified file.
    send_msg(
        &mut ws,
        "delta",
        json!({ "id": 0, "s": { "w1": { "x": 42 } } }),
    )
    .await;
    let save_res = router
        .clone()
        .oneshot(
            Request::get("/saveCurrentState/pledit/activeVariant/SeedGame")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_res.status(), StatusCode::OK);
    last_hash = wait_new_hash(&mut ws, &last_hash, "saveCurrentState").await;
    let saved_pl: Value =
        serde_json::from_slice(&fs::read(root.join("library/games/SeedGame/0.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved_pl["_meta"]["info"]["name"], "SeedGame",
        "saveCurrentState must preserve _meta.info in PL game files"
    );
    assert!(saved_pl["_meta"]["info"]["lastUpdate"].as_i64().is_some());

    // 3. addState adding a variant to PL:* via HTTP PUT (fifth segment is add_as_variant = target PL stateID).
    let vtt_bytes = {
        let mut buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            std::io::Write::write_all(
                &mut {
                    z.start_file("0.json", opts).unwrap();
                    &mut z
                },
                br#"{"_meta":{"version":24,"info":{"name":"SeedGame","variant":"v-put","description":"via-put"}},"w1":{"id":"w1","x":99}}"#,
            )
            .unwrap();
            z.finish().unwrap();
        }
        buf
    };
    let add_res = router
        .clone()
        .oneshot(
            Request::put("/addState/pledit/unused/file/seed.vtt/PL:games:SeedGame")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(vtt_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(add_res.status(), StatusCode::OK);
    last_hash = wait_new_hash(&mut ws, &last_hash, "addState add variant PL:*").await;

    // 4. addStateToPublicLibrary (first create a custom shelf game via addState, then publish it).
    let custom_vtt = {
        let mut buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            std::io::Write::write_all(
                &mut {
                    z.start_file("0.json", opts).unwrap();
                    &mut z
                },
                br#"{"_meta":{"version":24,"info":{"name":"NewPubGame"}},"w1":{"id":"w1"}}"#,
            )
            .unwrap();
            z.finish().unwrap();
        }
        buf
    };
    let add_custom = router
        .oneshot(
            Request::put("/addState/pledit/cust1/file/newpub.vtt")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(custom_vtt))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(add_custom.status(), StatusCode::OK);
    let _ = recv_until(&mut ws, "meta").await;
    send_msg(
        &mut ws,
        "addStateToPublicLibrary",
        json!({ "id": "cust1", "library": "games", "category": "Games" }),
    )
    .await;
    last_hash = wait_new_hash(&mut ws, &last_hash, "addStateToPublicLibrary").await;

    // 5. moveStateWithinPublicLibrary (Games -> Tutorials).
    send_msg(
        &mut ws,
        "moveStateWithinPublicLibrary",
        json!({
            "id": "PL:games:NewPubGame",
            "newLibrary": "tutorials",
            "newCategory": "Tutorials"
        }),
    )
    .await;
    last_hash = wait_new_hash(&mut ws, &last_hash, "moveStateWithinPublicLibrary").await;

    // 6. removeState on PL:*.
    send_msg(&mut ws, "removeState", json!("PL:tutorials:NewPubGame")).await;
    let _final_hash = wait_new_hash(&mut ws, &last_hash, "removeState PL:*").await;
}

#[tokio::test]
async fn state_resume_zero_missed_n_missed_and_rename_replay() {
    let (port, _state, _router, _tmp) = spawn_server().await;

    // 1. Legacy client never receives stateEpoch or resumeOk.
    let (mut leg, _, leg_state) = join_room(port, "/", "resumeroom", "Legacy").await;
    assert!(leg_state["args"]["_meta"].get("stateEpoch").is_none());

    // 2. Modern client joins with stateResume: 1.
    let mut mod1 = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut mod1).await["func"], "serverStart");
    send_msg(
        &mut mod1,
        "room",
        json!({
            "roomID": "resumeroom",
            "playerName": "Resumer",
            "capabilities": { "plSplit": 1, "stateResume": 1 }
        }),
    )
    .await;
    let caps = recv_until(&mut mod1, "serverCaps").await;
    assert_eq!(caps["args"]["stateResume"], 1);
    let init_state = recv_until(&mut mod1, "state").await;
    let epoch = init_state["args"]["_meta"]["stateEpoch"]
        .as_u64()
        .expect("stateEpoch");
    let init_delta_id = init_state["args"]["_meta"]["deltaID"]
        .as_u64()
        .expect("deltaID");
    assert!(epoch > 0);
    assert_eq!(init_delta_id, 0);
    let _ = mod1.close(None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 3. Reconnect with 0 missed deltas -> resumeOk with empty deltas, NO full state.
    let mut mod2 = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut mod2).await["func"], "serverStart");
    send_msg(
        &mut mod2,
        "room",
        json!({
            "roomID": "resumeroom",
            "playerName": "Resumer",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch, "deltaID": 0 }
        }),
    )
    .await;
    let ok0 = recv_until(&mut mod2, "resumeOk").await;
    assert_eq!(ok0["args"]["stateEpoch"], epoch);
    assert_eq!(ok0["args"]["deltaID"], 0);
    assert_eq!(ok0["args"]["deltas"].as_array().unwrap().len(), 0);
    let _ = mod2.close(None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 4. Legacy peer emits 3 deltas + rename with updateWidgets: true (4th delta via rename_player_in_widgets).
    send_msg(
        &mut leg,
        "delta",
        json!({ "id": 0, "s": { "s1": { "id": "s1", "player": "Legacy", "x": 1 } } }),
    )
    .await;
    send_msg(
        &mut leg,
        "delta",
        json!({ "id": 1, "s": { "s1": { "x": 2 } } }),
    )
    .await;
    send_msg(
        &mut leg,
        "delta",
        json!({ "id": 2, "s": { "s1": { "x": 3 } } }),
    )
    .await;
    send_msg(
        &mut leg,
        "rename",
        json!({ "oldName": "Legacy", "newName": "Legend", "updateWidgets": true }),
    )
    .await;
    let _ = recv_until(&mut leg, "rename").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 5. Reconnect from deltaID = 0 -> resumeOk replays all 4 deltas including rename_player_in_widgets!
    let mut mod3 = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut mod3).await["func"], "serverStart");
    send_msg(
        &mut mod3,
        "room",
        json!({
            "roomID": "resumeroom",
            "playerName": "Resumer",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch, "deltaID": 0 }
        }),
    )
    .await;
    let ok4 = recv_until(&mut mod3, "resumeOk").await;
    assert_eq!(ok4["args"]["stateEpoch"], epoch);
    assert_eq!(ok4["args"]["deltaID"], 4);
    let deltas = ok4["args"]["deltas"].as_array().unwrap();
    assert_eq!(deltas.len(), 4);
    assert_eq!(deltas[0]["id"], 1);
    assert_eq!(deltas[1]["id"], 2);
    assert_eq!(deltas[2]["id"], 3);
    assert_eq!(deltas[3]["id"], 4);
    assert_eq!(deltas[3]["s"]["s1"]["player"], "Legend");

    // 6. Future deltaID (> server) falls back cleanly to full state.
    let mut mod4 = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut mod4).await["func"], "serverStart");
    send_msg(
        &mut mod4,
        "room",
        json!({
            "roomID": "resumeroom",
            "playerName": "Resumer",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch, "deltaID": 999 }
        }),
    )
    .await;
    let fallback = recv_until(&mut mod4, "state").await;
    assert_eq!(fallback["args"]["_meta"]["stateEpoch"], epoch);
    assert_eq!(fallback["args"]["s1"]["player"], "Legend");
}

#[tokio::test]
async fn state_resume_eviction_and_epoch_bump_fallbacks() {
    let (port, _state, router, _tmp) = spawn_server().await;

    let mut sender = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut sender).await["func"], "serverStart");
    send_msg(
        &mut sender,
        "room",
        json!({
            "roomID": "evictroom",
            "playerName": "Sender",
            "capabilities": { "plSplit": 1, "stateResume": 1 }
        }),
    )
    .await;
    let init = recv_until(&mut sender, "state").await;
    let epoch1 = init["args"]["_meta"]["stateEpoch"].as_u64().unwrap();

    // Emit 260 deltas (> 256 ring-buffer cap).
    send_msg(
        &mut sender,
        "delta",
        json!({ "id": 0, "s": { "counter": { "id": "counter", "v": 1 } } }),
    )
    .await;
    for i in 2..=260u64 {
        send_msg(
            &mut sender,
            "delta",
            json!({ "id": i - 1, "s": { "counter": { "v": i } } }),
        )
        .await;
    }
    // Wait until server has processed all 260 deltas (use a deltaConfirm barrier).
    send_msg(
        &mut sender,
        "delta",
        json!({ "id": 260, "deltaSendId": "done", "s": { "counter": { "v": 261 } } }),
    )
    .await;
    loop {
        let m = recv_msg(&mut sender).await;
        if m["func"] == "deltaConfirm" && m["args"]["id"] == "done" {
            break;
        }
    }

    // 1. Evicted deltaID = 0 -> must fall back to full state.
    let mut old_cursor = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut old_cursor).await["func"], "serverStart");
    send_msg(
        &mut old_cursor,
        "room",
        json!({
            "roomID": "evictroom",
            "playerName": "Old",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch1, "deltaID": 0 }
        }),
    )
    .await;
    let fallback_state = recv_until(&mut old_cursor, "state").await;
    assert_eq!(fallback_state["args"]["counter"]["v"], 261);
    assert_eq!(fallback_state["args"]["_meta"]["deltaID"], 261);
    let _ = old_cursor.close(None).await;

    // 2. Recent deltaID = 256 -> resumeOk with 5 missed deltas (257..=261).
    let mut recent = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut recent).await["func"], "serverStart");
    send_msg(
        &mut recent,
        "room",
        json!({
            "roomID": "evictroom",
            "playerName": "Recent",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch1, "deltaID": 256 }
        }),
    )
    .await;
    let ok = recv_until(&mut recent, "resumeOk").await;
    assert_eq!(ok["args"]["deltaID"], 261);
    assert_eq!(ok["args"]["deltas"].as_array().unwrap().len(), 5);
    assert_eq!(ok["args"]["deltas"][0]["id"], 257);
    assert_eq!(ok["args"]["deltas"][4]["id"], 261);
    let _ = recent.close(None).await;

    // 3. PUT /state bumps stateEpoch and invalidates resume cursor.
    let put_res = router
        .clone()
        .oneshot(
            Request::put("/state/evictroom")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"_meta":{"version":24},"fresh":{"id":"fresh"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let after_put = recv_until(&mut sender, "state").await;
    let epoch2 = after_put["args"]["_meta"]["stateEpoch"].as_u64().unwrap();
    assert_ne!(epoch2, epoch1);

    let mut stale_epoch1 = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut stale_epoch1).await["func"], "serverStart");
    send_msg(
        &mut stale_epoch1,
        "room",
        json!({
            "roomID": "evictroom",
            "playerName": "Stale1",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch1, "deltaID": 261 }
        }),
    )
    .await;
    let put_fallback = recv_until(&mut stale_epoch1, "state").await;
    assert_eq!(put_fallback["args"]["_meta"]["stateEpoch"], epoch2);
    assert!(put_fallback["args"].get("fresh").is_some());
    let _ = stale_epoch1.close(None).await;

    // 4. PUT /setLegacyMode bumps stateEpoch and invalidates resume cursor.
    let leg_res = router
        .oneshot(
            Request::put("/setLegacyMode/evictroom/disableHolderImageWidget/true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(leg_res.status(), StatusCode::OK);
    let after_leg = recv_until(&mut sender, "state").await;
    let epoch3 = after_leg["args"]["_meta"]["stateEpoch"].as_u64().unwrap();
    assert_ne!(epoch3, epoch2);

    // 5. Room unload + reload from disk produces a new stateEpoch and falls back to full state.
    let _ = sender.close(None).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let mut reloaded = connect_ws(port, "/").await;
    assert_eq!(recv_msg(&mut reloaded).await["func"], "serverStart");
    send_msg(
        &mut reloaded,
        "room",
        json!({
            "roomID": "evictroom",
            "playerName": "Reloaded",
            "capabilities": { "plSplit": 1, "stateResume": 1 },
            "resume": { "stateEpoch": epoch3, "deltaID": 261 }
        }),
    )
    .await;
    let reload_state = recv_until(&mut reloaded, "state").await;
    let epoch4 = reload_state["args"]["_meta"]["stateEpoch"]
        .as_u64()
        .unwrap();
    assert_ne!(epoch4, epoch3);
    assert!(reload_state["args"].get("fresh").is_some());
}
