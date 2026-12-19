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
