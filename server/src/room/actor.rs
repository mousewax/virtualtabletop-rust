use std::fs;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::app::AppState;
use crate::error::AppError;
use crate::logging;
use crate::room::state::{
    ActiveRoomSummary, ClientCapabilities, DownloadPayload, OutboundMessage, ResumeRequest,
    RoomState,
};
use crate::room::RoomRegistry;

const IDLE_UNLOAD_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands dispatched to a room's dedicated `tokio` actor task.
pub enum RoomCommand {
    AddPlayer {
        session_id: u64,
        name: String,
        caps: ClientCapabilities,
        resume: Option<ResumeRequest>,
        tx: mpsc::Sender<OutboundMessage>,
    },
    RemovePlayer {
        session_id: u64,
    },
    ClientMessage {
        session_id: u64,
        func: String,
        args: Value,
    },
    GetHttpState {
        include_meta: bool,
        reply: oneshot::Sender<Value>,
    },
    SetHttpState {
        state: Map<String, Value>,
        reply: oneshot::Sender<()>,
    },
    SetLegacyMode {
        name: String,
        value: String,
        reply: oneshot::Sender<()>,
    },
    GetStateDetails {
        state_id: String,
        reply: oneshot::Sender<Option<Value>>,
    },
    GetActiveSummary {
        reply: oneshot::Sender<ActiveRoomSummary>,
    },
    WriteToFilesystem {
        reply: oneshot::Sender<()>,
    },
    AddShare {
        share_id: String,
        reply: oneshot::Sender<Result<String, AppError>>,
    },
    Download {
        state_id: Option<String>,
        variant_id: Option<String>,
        reply: oneshot::Sender<Result<DownloadPayload, AppError>>,
    },
    CreateTempState {
        temp_id: Option<String>,
        file_content: Option<Vec<u8>>,
        reply: oneshot::Sender<Result<String, AppError>>,
    },
    AddState {
        id: String,
        kind: String,
        src: Vec<u8>,
        src_name: String,
        add_as_variant: Option<String>,
        reply: oneshot::Sender<Result<(), AppError>>,
    },
    SaveCurrentState {
        mode: String,
        name: String,
        reply: oneshot::Sender<()>,
    },
    ReceiveState {
        zip_body: Vec<u8>,
        return_server: String,
        return_state: String,
        reply: oneshot::Sender<Result<(), AppError>>,
    },
    ReloadPublicLibrary {
        old_state_id: Option<String>,
        new_state_id: Option<String>,
    },
    AutosaveTick,
    Unload {
        reply: oneshot::Sender<()>,
    },
}

/// Spawn a room actor task that exclusively owns its `RoomState`.
pub async fn run_room_actor(
    actor_id: u64,
    room_id: String,
    app: Arc<AppState>,
    registry: RoomRegistry,
    mut cmd_rx: mpsc::Receiver<RoomCommand>,
    ready_tx: oneshot::Sender<()>,
) {
    let mut room = RoomState::new(room_id.clone(), app);
    room.load_from_disk();
    let _ = ready_tx.send(());

    let unload_sleep = tokio::time::sleep(IDLE_UNLOAD_TIMEOUT);
    tokio::pin!(unload_sleep);
    let mut idle_timer_active = true;

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    registry.remove_if_same(&room_id, actor_id);
                    room.unload();
                    return;
                };

                match cmd {
                    RoomCommand::AddPlayer { session_id, name, caps, resume, tx } => {
                        idle_timer_active = false;
                        room.add_player(session_id, name, caps, resume, tx);
                    }
                    RoomCommand::RemovePlayer { session_id } => {
                        let empty = room.remove_player(session_id);
                        if empty {
                            registry.remove_if_same(&room_id, actor_id);
                            room.unload();
                            return;
                        }
                    }
                    RoomCommand::ClientMessage { session_id, func, args } => {
                        room.handle_message_async(session_id, &func, args).await;
                    }
                    RoomCommand::GetHttpState { include_meta, reply } => {
                        let _ = reply.send(room.http_state(include_meta));
                    }
                    RoomCommand::SetHttpState { state, reply } => {
                        room.set_state(state, None, false);
                        let _ = reply.send(());
                    }
                    RoomCommand::SetLegacyMode { name, value, reply } => {
                        room.set_legacy_mode(&name, &value);
                        let _ = reply.send(());
                    }
                    RoomCommand::GetStateDetails { state_id, reply } => {
                        let details = room
                            .state
                            .get("_meta")
                            .and_then(|m| m.get("states"))
                            .and_then(|s| s.get(&state_id))
                            .cloned();
                        let _ = reply.send(details);
                    }
                    RoomCommand::GetActiveSummary { reply } => {
                        let _ = reply.send(room.active_summary());
                    }
                    RoomCommand::WriteToFilesystem { reply } => {
                        room.write_to_filesystem();
                        let _ = reply.send(());
                    }
                    RoomCommand::AddShare { share_id, reply } => {
                        let res = room.add_share(&share_id).await;
                        let _ = reply.send(res);
                    }
                    RoomCommand::Download { state_id, variant_id, reply } => {
                        let res = room.download(state_id.as_deref(), variant_id.as_deref()).await;
                        let _ = reply.send(res);
                    }
                    RoomCommand::CreateTempState { temp_id, file_content, reply } => {
                        let res = room.create_temp_state(temp_id.as_deref(), file_content).await;
                        let _ = reply.send(res);
                    }
                    RoomCommand::AddState { id, kind, src, src_name, add_as_variant, reply } => {
                        let res = room.add_state(&id, &kind, src, &src_name, add_as_variant.as_deref()).await;
                        let _ = reply.send(res);
                    }
                    RoomCommand::SaveCurrentState { mode, name, reply } => {
                        room.save_current_state(&mode, &name);
                        let _ = reply.send(());
                    }
                    RoomCommand::ReceiveState { zip_body, return_server, return_state, reply } => {
                        let res = room.receive_state(zip_body, &return_server, &return_state).await;
                        let _ = reply.send(res);
                    }
                    RoomCommand::ReloadPublicLibrary { old_state_id, new_state_id } => {
                        room.reload_public_library_games(
                            old_state_id.as_deref(),
                            new_state_id.as_deref(),
                        );
                    }
                    RoomCommand::AutosaveTick => {
                        room.update_time_statistics();
                        if let (Some(target), Some(bytes)) = (room.room_filename(), room.state_for_filesystem()) {
                            let coord = room.write_coord.clone();
                            let gen = coord.next_async_gen();
                            let mut temp_os = target.as_os_str().to_os_string();
                            temp_os.push(format!(".tmp-{}-{gen}", std::process::id()));
                            let temp_path = std::path::PathBuf::from(temp_os);
                            let rid = room.id.clone();
                            tokio::task::spawn_blocking(move || {
                                if let Err(err) = fs::write(&temp_path, &bytes) {
                                    let _ = fs::remove_file(&temp_path);
                                    logging::log(&format!("ERROR - autosaveRooms write failed for {rid}: {err}"));
                                    return;
                                }
                                if let Err(err) = coord.commit_async_rename(gen, &temp_path, &target) {
                                    logging::log(&format!("ERROR - autosaveRooms rename failed for {rid}: {err}"));
                                }
                            });
                        }
                    }
                    RoomCommand::Unload { reply } => {
                        registry.remove_if_same(&room_id, actor_id);
                        room.unload();
                        let _ = reply.send(());
                        return;
                    }
                }
            }
            () = &mut unload_sleep, if idle_timer_active => {
                if room.players.is_empty() {
                    if room.is_loading {
                        unload_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + IDLE_UNLOAD_TIMEOUT);
                    } else {
                        logging::log(&format!(
                            "unloading room {} after 5s without player connection",
                            room.id
                        ));
                        registry.remove_if_same(&room_id, actor_id);
                        room.unload();
                        return;
                    }
                } else {
                    idle_timer_active = false;
                }
            }
        }
    }
}
