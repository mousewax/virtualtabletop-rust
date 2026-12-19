pub mod actor;
pub mod archives;
pub mod state;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::{mpsc, oneshot};

use crate::app::AppState;
use crate::room::actor::{run_room_actor, RoomCommand};
use crate::room::state::{ActiveRoomSummary, RoomState};

const ROOM_CHANNEL_CAPACITY: usize = 256;

static NEXT_ACTOR_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct RoomHandle {
    pub actor_id: u64,
    pub tx: mpsc::Sender<RoomCommand>,
}

/// Lock-free-sharded registry mapping `roomID -> RoomActor` command sender.
#[derive(Clone, Default)]
pub struct RoomRegistry {
    rooms: Arc<DashMap<String, RoomHandle>>,
}

impl RoomRegistry {
    pub fn new() -> Self {
        Self {
            rooms: Arc::new(DashMap::new()),
        }
    }

    /// Look up or spawn the actor for `room_id`. Returns `None` if `room_id` has invalid chars.
    pub async fn ensure_room(&self, room_id: &str, app: Arc<AppState>) -> Option<RoomHandle> {
        if !RoomState::is_valid_room_id(room_id) {
            return None;
        }

        // Fast path: reuse existing open actor without waiting on entry lock.
        if let Some(existing) = self.rooms.get(room_id) {
            if !existing.tx.is_closed() {
                return Some(existing.clone());
            }
        }

        let (handle, ready_rx) = {
            match self.rooms.entry(room_id.to_string()) {
                Entry::Occupied(mut occ) => {
                    if !occ.get().tx.is_closed() {
                        return Some(occ.get().clone());
                    }
                    let (handle, rx, ready_tx, ready_rx) = Self::new_actor_channels();
                    let rid = room_id.to_string();
                    let reg = self.clone();
                    occ.insert(handle.clone());
                    tokio::spawn(run_room_actor(handle.actor_id, rid, app, reg, rx, ready_tx));
                    (handle, ready_rx)
                }
                Entry::Vacant(vac) => {
                    let (handle, rx, ready_tx, ready_rx) = Self::new_actor_channels();
                    let rid = room_id.to_string();
                    let reg = self.clone();
                    vac.insert(handle.clone());
                    tokio::spawn(run_room_actor(handle.actor_id, rid, app, reg, rx, ready_tx));
                    (handle, ready_rx)
                }
            }
        };

        let _ = ready_rx.await;
        Some(handle)
    }

    fn new_actor_channels() -> (
        RoomHandle,
        mpsc::Receiver<RoomCommand>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let actor_id = NEXT_ACTOR_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(ROOM_CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        (RoomHandle { actor_id, tx }, rx, ready_tx, ready_rx)
    }

    /// Send a command to `room_id`, automatically respawning once if the actor just exited.
    pub async fn send_command(
        &self,
        room_id: &str,
        app: Arc<AppState>,
        build_cmd: impl FnOnce() -> RoomCommand,
    ) -> bool {
        let Some(handle) = self.ensure_room(room_id, app).await else {
            return false;
        };
        handle.tx.send(build_cmd()).await.is_ok()
    }

    pub fn remove_if_same(&self, room_id: &str, actor_id: u64) {
        if let Entry::Occupied(occ) = self.rooms.entry(room_id.to_string()) {
            if occ.get().actor_id == actor_id {
                occ.remove();
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.rooms.len()
    }

    pub async fn active_summaries(&self) -> Vec<ActiveRoomSummary> {
        let handles: Vec<RoomHandle> = self.rooms.iter().map(|e| e.value().clone()).collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let (reply_tx, reply_rx) = oneshot::channel();
            if handle
                .tx
                .send(RoomCommand::GetActiveSummary { reply: reply_tx })
                .await
                .is_ok()
            {
                if let Ok(summary) = reply_rx.await {
                    out.push(summary);
                }
            }
        }
        out
    }

    pub async fn autosave_all(&self) {
        let handles: Vec<RoomHandle> = self.rooms.iter().map(|e| e.value().clone()).collect();
        for handle in handles {
            let _ = handle.tx.send(RoomCommand::AutosaveTick).await;
        }
    }

    pub async fn reload_public_library_all(
        &self,
        old_state_id: Option<String>,
        new_state_id: Option<String>,
    ) {
        let handles: Vec<RoomHandle> = self.rooms.iter().map(|e| e.value().clone()).collect();
        for handle in handles {
            let _ = handle
                .tx
                .send(RoomCommand::ReloadPublicLibrary {
                    old_state_id: old_state_id.clone(),
                    new_state_id: new_state_id.clone(),
                })
                .await;
        }
    }

    pub async fn unload_all(&self) {
        let handles: Vec<RoomHandle> = self.rooms.iter().map(|e| e.value().clone()).collect();
        for handle in handles {
            let (reply_tx, reply_rx) = oneshot::channel();
            if handle
                .tx
                .send(RoomCommand::Unload { reply: reply_tx })
                .await
                .is_ok()
            {
                let _ = reply_rx.await;
            }
        }
    }
}
