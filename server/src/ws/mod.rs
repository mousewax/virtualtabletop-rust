use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{header, Method, Request};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::app::AppState;
use crate::logging;
use crate::room::actor::RoomCommand;
use crate::room::state::{ClientCapabilities, OutboundMessage, ResumeRequest};

const CLIENT_OUTBOUND_CAPACITY: usize = 512;

/// Intercepts `GET` requests carrying `Upgrade: websocket` on any URL path,
/// matching `server.on('upgrade', ...)` in `server/websocket.mjs`.
pub async fn ws_upgrade_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let is_ws_upgrade = req.method() == Method::GET
        && req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    if !is_ws_upgrade {
        return next.run(req).await;
    }

    let (mut parts, _body) = req.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(ws) => ws.on_upgrade(move |socket| handle_socket(socket, state)),
        Err(rejection) => {
            use axum::response::IntoResponse;
            rejection.into_response()
        }
    }
}

async fn handle_socket(socket: WebSocket, app: Arc<AppState>) {
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundMessage>(CLIENT_OUTBOUND_CAPACITY);

    let lag_ms = app
        .config
        .get("simulateServerLag")
        .as_u64()
        .or_else(|| {
            app.config
                .get("simulateServerLag")
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
        })
        .unwrap_or(0);

    // Send `serverStart` immediately on connect, matching Connection constructor in server/connection.mjs.
    let _ = out_tx.try_send(OutboundMessage::new(
        "serverStart",
        Value::from(app.server_start),
    ));

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if lag_ms > 0 {
                tokio::time::sleep(Duration::from_millis(lag_ms)).await;
            }
            if ws_sender.send(Message::Text(msg.json)).await.is_err() {
                break;
            }
        }
        let _ = ws_sender.send(Message::Close(None)).await;
    });

    let mut attached: Option<(String, u64)> = None;

    while let Some(frame_result) = ws_receiver.next().await {
        let msg = match frame_result {
            Ok(m) => m,
            Err(err) => {
                logging::log(&format!("ERROR - GENERIC errorReceived - {err}"));
                let _ = out_tx
                    .send(OutboundMessage::new(
                        "internal_error",
                        Value::String("unknown".to_string()),
                    ))
                    .await;
                break;
            }
        };

        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Binary(b) => match String::from_utf8(b.to_vec()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = out_tx
                        .send(OutboundMessage::new(
                            "internal_error",
                            Value::String("unknown".to_string()),
                        ))
                        .await;
                    break;
                }
            },
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => continue,
        };

        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                logging::log(&format!("ERROR - GENERIC messageReceived - {err}"));
                let _ = out_tx
                    .send(OutboundMessage::new(
                        "internal_error",
                        Value::String("unknown".to_string()),
                    ))
                    .await;
                break;
            }
        };

        let Some(func) = parsed.get("func").and_then(Value::as_str) else {
            let _ = out_tx
                .send(OutboundMessage::new(
                    "internal_error",
                    Value::String("unknown".to_string()),
                ))
                .await;
            break;
        };
        let args = parsed.get("args").cloned().unwrap_or(Value::Null);

        if func == "room" {
            let room_id = args
                .get("roomID")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let player_name = args
                .get("playerName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let caps = ClientCapabilities::from_join_args(&args);
            let resume = ResumeRequest::from_join_args(&args);

            if let Some(handle) = app.rooms.ensure_room(&room_id, app.clone()).await {
                let session_id = app.next_session_id();
                if handle
                    .tx
                    .send(RoomCommand::AddPlayer {
                        session_id,
                        name: player_name,
                        caps,
                        resume,
                        tx: out_tx.clone(),
                    })
                    .await
                    .is_ok()
                {
                    attached = Some((room_id, session_id));
                }
            } else {
                let _ = out_tx
                    .send(OutboundMessage::new("error", json!("404 - Invalid room.")))
                    .await;
            }
            continue;
        }

        if let Some((ref room_id, session_id)) = attached {
            let func_owned = func.to_string();
            let args_clone = args.clone();
            let sent = app
                .rooms
                .send_command(room_id, app.clone(), move || RoomCommand::ClientMessage {
                    session_id,
                    func: func_owned,
                    args: args_clone,
                })
                .await;
            if !sent {
                break;
            }
        }
    }

    if let Some((room_id, session_id)) = attached {
        if let Some(handle) = app.rooms.ensure_room(&room_id, app.clone()).await {
            let _ = handle
                .tx
                .send(RoomCommand::RemovePlayer { session_id })
                .await;
        }
    }

    drop(out_tx);
    let _ = writer_task.await;
}
