use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rand::Rng;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::app::AppState;
use crate::color;
use crate::file_writer::{copy_file_atomic, write_file_atomic};
use crate::layout;
use crate::logging;
use crate::updater;

static ROOM_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("valid room id regex"));
static SANITIZE_STATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]").expect("valid sanitize state regex"));
static SANITIZE_PL_DIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9 _-]").expect("valid sanitize pl dir regex"));
static ASSET_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/assets/-?[0-9]+_[0-9]+").expect("valid asset ref regex"));
static TEMP_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+|[0-9a-z]{4})[0-9a-z]{4}$").expect("valid temp suffix regex")
});
static NUMERIC_VARIANT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+$").expect("valid numeric variant regex"));
static OLD_PL_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/library/(?:(Tutorial|Assets) - )?(.*)\.vtt").expect("valid old pl regex")
});

static NEXT_WRITE_ID: AtomicU64 = AtomicU64::new(1);

/// Pre-serialized JSON envelope sent to WebSocket writer tasks.
/// Cloning shares the underlying refcounted UTF-8 buffer across all recipients.
#[derive(Debug, Clone)]
pub struct OutboundMessage {
    pub json: axum::extract::ws::Utf8Bytes,
}

impl OutboundMessage {
    pub fn new(func: impl Into<String>, args: Value) -> Self {
        #[derive(Serialize)]
        struct Envelope {
            func: String,
            args: Value,
        }
        let encoded = serde_json::to_string(&Envelope {
            func: func.into(),
            args,
        })
        .unwrap_or_else(|_| "{\"func\":\"internal_error\",\"args\":\"unknown\"}".to_string());
        Self {
            json: encoded.into(),
        }
    }
}

/// Summary exposed on the optional `adminURL` page.
#[derive(Debug, Clone)]
pub struct ActiveRoomSummary {
    pub id: String,
    pub game: Option<String>,
    pub players: Vec<String>,
    pub delta_id: u64,
}

/// Downloadable archive returned by `RoomState::download`.
#[derive(Debug, Clone)]
pub struct DownloadPayload {
    pub name: String,
    pub content_type: &'static str,
    pub content: Vec<u8>,
}

/// Maximum JS safe integer (`2^53 - 1`) so `stateEpoch` round-trips losslessly through JSON/JS.
const MAX_SAFE_STATE_EPOCH: u64 = (1u64 << 53) - 1;
const DELTA_HISTORY_MAX_COUNT: usize = 256;
const DELTA_HISTORY_MAX_BYTES: usize = 1024 * 1024;

struct BufferedDelta {
    id: u64,
    value: Value,
    byte_len: usize,
}

fn generate_state_epoch(avoid: u64) -> u64 {
    let mut rng = rand::thread_rng();
    loop {
        let candidate = rng.gen_range(1..=MAX_SAFE_STATE_EPOCH);
        if candidate != avoid {
            return candidate;
        }
    }
}

/// Optional resume cursor sent by a `stateResume`-capable client on `room` join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeRequest {
    pub state_epoch: u64,
    pub delta_id: u64,
}

impl ResumeRequest {
    pub fn from_join_args(args: &Value) -> Option<Self> {
        let obj = args.get("resume")?.as_object()?;
        let state_epoch = obj.get("stateEpoch")?.as_u64()?;
        let delta_id = obj.get("deltaID")?.as_u64()?;
        if state_epoch == 0 {
            return None;
        }
        Some(Self {
            state_epoch,
            delta_id,
        })
    }
}

/// Opt-in protocol capabilities advertised by a client on the `room` join message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub pl_split: u8,
    pub state_resume: u8,
}

impl ClientCapabilities {
    pub fn from_join_args(args: &Value) -> Self {
        let Some(caps) = args.get("capabilities").and_then(Value::as_object) else {
            return Self::default();
        };
        let pl_split = caps
            .get("plSplit")
            .and_then(Value::as_u64)
            .map(|v| v.min(u8::MAX as u64) as u8)
            .unwrap_or(0);
        let state_resume = caps
            .get("stateResume")
            .and_then(Value::as_u64)
            .map(|v| v.min(u8::MAX as u64) as u8)
            .unwrap_or(0);
        Self {
            pl_split,
            state_resume,
        }
    }

    pub fn has_any(self) -> bool {
        self.pl_split >= 1 || self.state_resume >= 1
    }

    pub fn to_server_caps_json(self) -> Value {
        let mut map = Map::new();
        if self.pl_split >= 1 {
            map.insert("plSplit".to_string(), Value::from(1));
        }
        if self.state_resume >= 1 {
            map.insert("stateResume".to_string(), Value::from(1));
        }
        Value::Object(map)
    }
}

/// Per-connection state tracked inside the room actor.
pub struct PlayerSession {
    pub session_id: u64,
    pub name: String,
    pub caps: ClientCapabilities,
    pub tx: mpsc::Sender<OutboundMessage>,
    pub latest_delta_id_by_other: u64,
    pub waiting_for_state_confirmation: bool,
    pub possibly_conflicting_deltas: Vec<Value>,
}

impl PlayerSession {
    pub fn send(&mut self, func: &str, args: Value) {
        if func == "delta" {
            self.possibly_conflicting_deltas.push(args.clone());
            if let Some(id) = args.get("id").and_then(Value::as_u64) {
                self.latest_delta_id_by_other = id;
            }
        }
        // Bounded channel: drop slow consumers cleanly without blocking the room actor.
        let _ = self.tx.try_send(OutboundMessage::new(func, args));
    }

    pub fn send_encoded(&mut self, func: &str, args: Option<&Value>, encoded: OutboundMessage) {
        if func == "delta" {
            if let Some(a) = args {
                self.possibly_conflicting_deltas.push(a.clone());
                if let Some(id) = a.get("id").and_then(Value::as_u64) {
                    self.latest_delta_id_by_other = id;
                }
            }
        }
        // Bounded channel: drop slow consumers cleanly without blocking the room actor.
        let _ = self.tx.try_send(encoded);
    }

    fn send_error(&mut self, code: u16, message: &str) {
        let _ = self.tx.try_send(OutboundMessage::new(
            "error",
            Value::String(format!("{code} - {message}")),
        ));
    }

    fn rename(&mut self, new_name: String) {
        self.name = new_name.clone();
        self.send("rename", Value::String(new_name));
    }
}

struct InputTarget {
    name: String,
    session_id: u64,
}

struct InputRequest {
    from_session: u64,
    remaining: Vec<InputTarget>,
}

struct InputBlock {
    from_session: u64,
    header: Value,
    waiting_for: Vec<String>,
}

/// Guards async autosave renames against newer synchronous saves or empty-room deletions.
#[derive(Clone, Default)]
pub struct WriteCoordinator {
    /// Holds the latest scheduled generation ID; `0` cancels pending async writes.
    inner: Arc<Mutex<u64>>,
}

impl WriteCoordinator {
    pub fn next_async_gen(&self) -> u64 {
        let id = NEXT_WRITE_ID.fetch_add(1, Ordering::Relaxed);
        *self.inner.lock() = id;
        id
    }

    pub fn cancel_pending(&self) {
        *self.inner.lock() = 0;
    }

    pub fn commit_async_rename(
        &self,
        gen: u64,
        temp_path: &PathBuf,
        target_path: &PathBuf,
    ) -> std::io::Result<()> {
        let mut guard = self.inner.lock();
        if *guard == gen {
            let res = fs::rename(temp_path, target_path);
            *guard = 0;
            res
        } else {
            let _ = fs::remove_file(temp_path);
            Ok(())
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn random_base36(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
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

fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn empty_room_state() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "_meta".to_string(),
        json!({
            "version": 1,
            "metaVersion": 1,
            "players": {},
            "states": {},
            "starred": {}
        }),
    );
    m
}

/// Exclusive mutable state owned by a single `RoomActor` task.
pub struct RoomState {
    pub id: String,
    pub app: Arc<AppState>,
    pub state: Map<String, Value>,
    pub players: Vec<PlayerSession>,
    pub delta_id: u64,
    pub state_epoch: u64,
    delta_history: VecDeque<BufferedDelta>,
    delta_history_bytes: usize,
    pub is_loading: bool,
    pub last_statistics_delta_id: u64,
    last_mouse_state: HashMap<u64, Value>,
    waiting_for_delta_from: Option<u64>,
    input_requests: HashMap<String, InputRequest>,
    input_blocks: HashMap<String, InputBlock>,
    tracing_filename: Option<PathBuf>,
    pub write_coord: WriteCoordinator,
}

impl RoomState {
    pub fn new(id: String, app: Arc<AppState>) -> Self {
        Self {
            id,
            app,
            state: Map::new(),
            players: Vec::new(),
            delta_id: 0,
            state_epoch: generate_state_epoch(0),
            delta_history: VecDeque::new(),
            delta_history_bytes: 0,
            is_loading: false,
            last_statistics_delta_id: 0,
            last_mouse_state: HashMap::new(),
            waiting_for_delta_from: None,
            input_requests: HashMap::new(),
            input_blocks: HashMap::new(),
            tracing_filename: None,
            write_coord: WriteCoordinator::default(),
        }
    }

    pub fn is_valid_room_id(id: &str) -> bool {
        ROOM_ID_RE.is_match(id)
    }

    pub fn room_filename(&self) -> Option<PathBuf> {
        if !Self::is_valid_room_id(&self.id) {
            return None;
        }
        Some(
            self.app
                .config
                .directory("save")
                .join("rooms")
                .join(format!("{}.json", self.id)),
        )
    }

    pub fn variant_filename(&self, state_id: &str, variant_id: &str) -> PathBuf {
        if state_id.starts_with("PL:") && NUMERIC_VARIANT_RE.is_match(variant_id) {
            let pl = self
                .app
                .public_library
                .get_games(&self.app.config, &self.app.statistics);
            if let Some(rel) = pl
                .get(state_id)
                .and_then(|s| s.get("publicLibrary"))
                .and_then(Value::as_str)
            {
                return self
                    .app
                    .config
                    .directory("library")
                    .join(rel)
                    .join(format!("{variant_id}.json"));
            }
        }
        let s_clean = SANITIZE_STATE_RE.replace_all(state_id, "_");
        let v_clean = SANITIZE_STATE_RE.replace_all(variant_id, "_");
        self.app
            .config
            .directory("save")
            .join("states")
            .join(format!("{}-{s_clean}-{v_clean}.json", self.id))
    }

    pub fn meta_mut(&mut self) -> &mut Map<String, Value> {
        let entry = self
            .state
            .entry("_meta".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        entry.as_object_mut().expect("ensured object")
    }

    pub fn meta(&self) -> Option<&Map<String, Value>> {
        self.state.get("_meta").and_then(Value::as_object)
    }

    pub fn ensure_meta_map(&mut self, key: &str) -> &mut Map<String, Value> {
        let meta = self.meta_mut();
        let entry = meta
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        entry.as_object_mut().expect("ensured object")
    }

    pub fn active_summary(&self) -> ActiveRoomSummary {
        let game = self.meta().and_then(|meta| {
            let state_id = meta.get("activeState")?.get("stateID")?.as_str()?;
            meta.get("states")?
                .get(state_id)?
                .get("name")?
                .as_str()
                .map(String::from)
        });
        ActiveRoomSummary {
            id: self.id.clone(),
            game,
            players: self.players.iter().map(|p| p.name.clone()).collect(),
            delta_id: self.delta_id,
        }
    }

    /// Bump `state_epoch` and clear the delta ring buffer on any non-delta full state replacement.
    pub fn bump_state_epoch(&mut self) {
        self.state_epoch = generate_state_epoch(self.state_epoch);
        self.delta_history.clear();
        self.delta_history_bytes = 0;
    }

    fn push_delta_history(&mut self, id: u64, delta: &Value) {
        let byte_len = serde_json::to_vec(delta)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if byte_len > DELTA_HISTORY_MAX_BYTES {
            self.delta_history.clear();
            self.delta_history_bytes = 0;
            return;
        }
        self.delta_history.push_back(BufferedDelta {
            id,
            value: delta.clone(),
            byte_len,
        });
        self.delta_history_bytes += byte_len;
        while self.delta_history.len() > DELTA_HISTORY_MAX_COUNT
            || self.delta_history_bytes > DELTA_HISTORY_MAX_BYTES
        {
            if let Some(evicted) = self.delta_history.pop_front() {
                self.delta_history_bytes =
                    self.delta_history_bytes.saturating_sub(evicted.byte_len);
            } else {
                break;
            }
        }
    }

    fn try_build_resume_deltas(&self, resume: ResumeRequest) -> Option<Vec<Value>> {
        if resume.state_epoch == 0 || resume.state_epoch != self.state_epoch {
            return None;
        }
        if resume.delta_id > self.delta_id {
            return None;
        }
        if resume.delta_id == self.delta_id {
            return Some(Vec::new());
        }
        let needed_first = resume.delta_id + 1;
        let front = self.delta_history.front()?;
        if front.id > needed_first {
            return None;
        }
        let mut expected = needed_first;
        let mut out = Vec::with_capacity((self.delta_id - resume.delta_id) as usize);
        for entry in &self.delta_history {
            if entry.id < needed_first {
                continue;
            }
            if entry.id != expected {
                return None;
            }
            out.push(entry.value.clone());
            expected += 1;
        }
        if expected == self.delta_id + 1 {
            Some(out)
        } else {
            None
        }
    }

    /// Initial load from disk (or creation of an empty room), matching `Room.load()`.
    pub fn load_from_disk(&mut self) {
        self.is_loading = true;
        self.bump_state_epoch();
        let room_file = self.room_filename();
        let loaded = room_file.as_ref().and_then(|p| fs::read(p).ok());

        match loaded {
            None => {
                logging::log(&format!("creating room {}", self.id));
                let mut state = empty_room_state();
                let _ = updater::update_file(&mut state);
                self.state = state;
                self.merge_public_library_games();
                if self.app.config.get_bool_strict_js("forceTracing") {
                    self.set_trace_enabled();
                }
            }
            Some(bytes) => {
                logging::log(&format!("loading room {}", self.id));
                let mut state: Map<String, Value> =
                    serde_json::from_slice(&bytes).unwrap_or_else(|_| empty_room_state());
                if let Err(err) = updater::update_file(&mut state) {
                    logging::log(&format!("WARNING: updating room {} failed: {err}", self.id));
                }
                self.state = state;
                self.merge_public_library_games();

                if self.app.config.get_bool_strict_js("forceTracing") || self.trace_is_enabled() {
                    self.set_trace_enabled();
                }

                self.migrate_old_public_library_links();
                self.migrate_broken_save_without_version();
                self.remove_invalid_public_library_links(None);
                self.remove_states_without_variants(None);

                self.normalize_room_game_settings(None);
                self.broadcast_state(None);
            }
        }
        self.is_loading = false;
    }

    fn merge_public_library_games(&mut self) {
        let pl = self
            .app
            .public_library
            .get_games(&self.app.config, &self.app.statistics);
        let states = self.ensure_meta_map("states");
        for (k, v) in pl {
            states.insert(k, v);
        }
    }

    pub fn reload_public_library_games(
        &mut self,
        old_state_id: Option<&str>,
        new_state_id: Option<&str>,
    ) {
        if let (Some(old_id), Some(new_id)) = (old_state_id, new_state_id) {
            if old_id != new_id {
                let meta = self.meta_mut();
                if let Some(active) = meta.get_mut("activeState").and_then(Value::as_object_mut) {
                    for key in ["stateID", "saveStateID", "linkStateID"] {
                        if active.get(key).and_then(Value::as_str) == Some(old_id) {
                            active.insert(key.to_string(), Value::String(new_id.to_string()));
                        }
                    }
                }
                if let Some(states) = meta.get_mut("states").and_then(Value::as_object_mut) {
                    for st in states.values_mut() {
                        let Some(st_obj) = st.as_object_mut() else {
                            continue;
                        };
                        for key in ["saveState", "saveLinkState"] {
                            if st_obj.get(key).and_then(Value::as_str) == Some(old_id) {
                                st_obj.insert(key.to_string(), Value::String(new_id.to_string()));
                            }
                        }
                        if let Some(variants) =
                            st_obj.get_mut("variants").and_then(Value::as_array_mut)
                        {
                            for variant in variants {
                                if let Some(v_obj) = variant.as_object_mut() {
                                    if v_obj.get("plStateID").and_then(Value::as_str)
                                        == Some(old_id)
                                    {
                                        v_obj.insert(
                                            "plStateID".to_string(),
                                            Value::String(new_id.to_string()),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let states = self.ensure_meta_map("states");
        states.retain(|k, _| !k.starts_with("PL:"));
        self.merge_public_library_games();
        self.send_meta_update();
    }

    pub fn add_player(
        &mut self,
        session_id: u64,
        name: String,
        caps: ClientCapabilities,
        resume: Option<ResumeRequest>,
        tx: mpsc::Sender<OutboundMessage>,
    ) {
        logging::log(&format!("adding player {name} to room {}", self.id));
        let mut player = PlayerSession {
            session_id,
            name: name.clone(),
            caps,
            tx,
            latest_delta_id_by_other: self.delta_id,
            waiting_for_state_confirmation: false,
            possibly_conflicting_deltas: Vec::new(),
        };
        player.send("sessionID", Value::from(session_id));
        if caps.has_any() {
            player.send("serverCaps", caps.to_server_caps_json());
        }
        self.players.push(player);

        let needs_color = !self
            .meta()
            .and_then(|m| m.get("players"))
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(&name));
        if needs_color {
            let new_color = self.new_player_color();
            self.ensure_meta_map("players")
                .insert(name.clone(), Value::String(new_color));
        }

        self.send_meta_update();
        let delta_id = self.delta_id;
        self.meta_mut()
            .insert("deltaID".to_string(), Value::from(delta_id));

        let redirect_url = self
            .meta()
            .and_then(|m| m.get("redirectTo"))
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .map(|u| format!("{u}/{}", self.id));

        if let Some(url) = redirect_url {
            if let Some(p) = self.player_mut(session_id) {
                p.send("redirect", Value::String(url));
            }
        } else {
            let resume_deltas = if caps.state_resume >= 1 {
                resume.and_then(|r| self.try_build_resume_deltas(r))
            } else {
                None
            };
            let snapshots: Vec<Value> = self
                .players
                .iter()
                .filter(|other| other.session_id != session_id)
                .filter_map(|other| {
                    let ms = self.last_mouse_state.get(&other.session_id)?;
                    Some(json!({
                        "player": other.name,
                        "mouseState": {
                            "inactive": true,
                            "editMode": ms.get("editMode").cloned().unwrap_or(Value::Null),
                            "activeOverlay": ms.get("activeOverlay").cloned().unwrap_or(Value::Null),
                        }
                    }))
                })
                .collect();

            if let Some(deltas) = resume_deltas {
                let resume_payload = json!({
                    "stateEpoch": self.state_epoch,
                    "deltaID": self.delta_id,
                    "deltas": deltas
                });
                if let Some(p) = self.player_mut(session_id) {
                    p.send("resumeOk", resume_payload);
                    for snap in snapshots {
                        p.send("mouse", snap);
                    }
                }
            } else {
                let initial_state = self.state_payload_for_caps(caps);
                if let Some(p) = self.player_mut(session_id) {
                    p.send("state", initial_state);
                    for snap in snapshots {
                        p.send("mouse", snap);
                    }
                }
            }
        }

        if self.trace_is_enabled() {
            self.trace("addPlayer", json!({ "player": name }));
            if let Some(p) = self.player_mut(session_id) {
                p.send("tracing", Value::String("enable".to_string()));
            }
        }
    }

    /// Removes a player session. Returns `true` if the room is now empty and should unload.
    pub fn remove_player(&mut self, session_id: u64) -> bool {
        let Some(pos) = self.players.iter().position(|p| p.session_id == session_id) else {
            return self.players.is_empty();
        };
        let player = self.players.remove(pos);
        self.trace("removePlayer", json!({ "player": player.name }));
        logging::log(&format!(
            "removing player {} from room {}",
            player.name, self.id
        ));
        self.last_mouse_state.remove(&session_id);
        self.cleanup_input_for_player(session_id, &player.name);

        if player.name.starts_with("Guest")
            && !self.players.iter().any(|p| p.name == player.name)
            && !self.player_is_referenced_in_widgets(&player.name)
        {
            self.ensure_meta_map("players").shift_remove(&player.name);
        }

        self.send_meta_update();
        self.players.is_empty()
    }

    pub fn player_mut(&mut self, session_id: u64) -> Option<&mut PlayerSession> {
        self.players.iter_mut().find(|p| p.session_id == session_id)
    }

    fn new_player_color(&mut self) -> String {
        let players = self.ensure_meta_map("players").clone();
        color::random_hue(&players)
    }

    fn player_is_referenced_in_widgets(&self, name: &str) -> bool {
        self.state.values().any(|w| {
            let Some(obj) = w.as_object() else {
                return false;
            };
            ["owner", "player", "artist"]
                .iter()
                .any(|prop| match obj.get(*prop) {
                    Some(Value::String(s)) => s == name,
                    Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(name)),
                    _ => false,
                })
        })
    }

    pub fn broadcast(&mut self, func: &str, args: Value, except_session: Option<u64>) {
        if func != "mouse" {
            let except_name = except_session
                .and_then(|sid| self.players.iter().find(|p| p.session_id == sid))
                .map(|p| p.name.clone());
            self.trace(
                "broadcast",
                json!({ "func": func, "args": args, "exceptPlayer": except_name }),
            );
        }
        let delta_args = (func == "delta").then_some(&args);
        let encoded = OutboundMessage::new(func, args.clone());
        for player in &mut self.players {
            if Some(player.session_id) != except_session {
                player.send_encoded(func, delta_args, encoded.clone());
            }
        }
    }

    fn meta_without_pl(&self) -> Map<String, Value> {
        let mut meta = self
            .state
            .get("_meta")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(states) = meta.get_mut("states").and_then(Value::as_object_mut) {
            states.retain(|k, _| !k.starts_with("PL:"));
        }
        meta
    }

    fn meta_payload_for(&self, split_pl: bool) -> Value {
        let active_players: Vec<Value> = self
            .players
            .iter()
            .map(|p| Value::String(p.name.clone()))
            .collect();
        let sessions: Vec<Value> = self
            .players
            .iter()
            .map(|p| json!({ "sessionID": p.session_id, "player": p.name }))
            .collect();
        if split_pl {
            let pl_hash = self.app.public_library.current_pl_hash(&self.app.config);
            let pl_stats_version = self.app.statistics.version();
            json!({
                "meta": Value::Object(self.meta_without_pl()),
                "activePlayers": active_players,
                "sessions": sessions,
                "plHash": pl_hash,
                "plStatsVersion": pl_stats_version
            })
        } else {
            let meta = self
                .state
                .get("_meta")
                .cloned()
                .unwrap_or_else(|| json!({}));
            json!({
                "meta": meta,
                "activePlayers": active_players,
                "sessions": sessions
            })
        }
    }

    fn state_payload_for_caps(&self, caps: ClientCapabilities) -> Value {
        let split_pl = caps.pl_split >= 1;
        let include_epoch = caps.state_resume >= 1;
        if !split_pl && !include_epoch {
            return Value::Object(self.state.clone());
        }
        let mut state_copy = self.state.clone();
        let mut meta = if split_pl {
            self.meta_without_pl()
        } else {
            self.state
                .get("_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        if split_pl {
            meta.insert(
                "plHash".to_string(),
                Value::String(self.app.public_library.current_pl_hash(&self.app.config)),
            );
            meta.insert(
                "plStatsVersion".to_string(),
                Value::from(self.app.statistics.version()),
            );
        }
        if include_epoch {
            meta.insert("stateEpoch".to_string(), Value::from(self.state_epoch));
            meta.insert("deltaID".to_string(), Value::from(self.delta_id));
        }
        state_copy.insert("_meta".to_string(), Value::Object(meta));
        Value::Object(state_copy)
    }

    pub fn broadcast_state(&mut self, except_session: Option<u64>) {
        if self.players.is_empty() {
            return;
        }
        // Group recipients by the up-to-4 capability combinations so each variant is serialized once.
        let mut variants: HashMap<(bool, bool), OutboundMessage> = HashMap::new();
        let mut traced = false;

        for player in &mut self.players {
            if Some(player.session_id) == except_session {
                continue;
            }
            let key = (player.caps.pl_split >= 1, player.caps.state_resume >= 1);
            let encoded = match variants.entry(key) {
                std::collections::hash_map::Entry::Occupied(occ) => occ.get().clone(),
                std::collections::hash_map::Entry::Vacant(vac) => {
                    let payload = if key == (false, false) {
                        Value::Object(self.state.clone())
                    } else {
                        let mut state_copy = self.state.clone();
                        let mut meta = self
                            .state
                            .get("_meta")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if key.0 {
                            if let Some(states) =
                                meta.get_mut("states").and_then(Value::as_object_mut)
                            {
                                states.retain(|k, _| !k.starts_with("PL:"));
                            }
                            meta.insert(
                                "plHash".to_string(),
                                Value::String(
                                    self.app.public_library.current_pl_hash(&self.app.config),
                                ),
                            );
                            meta.insert(
                                "plStatsVersion".to_string(),
                                Value::from(self.app.statistics.version()),
                            );
                        }
                        if key.1 {
                            meta.insert("stateEpoch".to_string(), Value::from(self.state_epoch));
                            meta.insert("deltaID".to_string(), Value::from(self.delta_id));
                        }
                        state_copy.insert("_meta".to_string(), Value::Object(meta));
                        Value::Object(state_copy)
                    };
                    traced = true;
                    vac.insert(OutboundMessage::new("state", payload)).clone()
                }
            };
            player.send_encoded("state", None, encoded);
        }
        if traced {
            let snapshot = Value::Object(self.state.clone());
            self.trace(
                "broadcast",
                json!({ "func": "state", "args": snapshot, "exceptPlayer": Value::Null }),
            );
        }
    }

    pub fn send_meta_update(&mut self) {
        if self.players.is_empty() {
            return;
        }
        let has_legacy = self.players.iter().any(|p| p.caps.pl_split == 0);
        let has_split = self.players.iter().any(|p| p.caps.pl_split >= 1);

        if has_legacy {
            let legacy_args = self.meta_payload_for(false);
            self.trace(
                "broadcast",
                json!({ "func": "meta", "args": legacy_args, "exceptPlayer": Value::Null }),
            );
            let encoded = OutboundMessage::new("meta", legacy_args);
            for player in &mut self.players {
                if player.caps.pl_split == 0 {
                    player.send_encoded("meta", None, encoded.clone());
                }
            }
        }
        if has_split {
            let split_args = self.meta_payload_for(true);
            if !has_legacy {
                self.trace(
                    "broadcast",
                    json!({ "func": "meta", "args": split_args, "exceptPlayer": Value::Null }),
                );
            }
            let encoded = OutboundMessage::new("meta", split_args);
            for player in &mut self.players {
                if player.caps.pl_split >= 1 {
                    player.send_encoded("meta", None, encoded.clone());
                }
            }
        }
    }

    /// Handle an incoming WebSocket message from `session_id`.
    pub fn handle_message(&mut self, session_id: u64, func: &str, args: Value) {
        if !matches!(func, "delta" | "mouse" | "trace") {
            let name = self
                .players
                .iter()
                .find(|p| p.session_id == session_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            self.trace(
                "messageReceived",
                json!({ "player": name, "func": func, "args": args }),
            );
        }

        match func {
            "addLocalPlayer" => {
                let name = args.get("player").and_then(Value::as_str).unwrap_or("");
                self.add_local_player(name);
            }
            "audio" => self.play_audio(args),
            "confirm" => {
                if let Some(p) = self.player_mut(session_id) {
                    p.waiting_for_state_confirmation = false;
                }
            }
            "delta" => self.handle_client_delta(session_id, args),
            "editState" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let meta = args
                    .get("meta")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let variant_input = args
                    .get("variantInput")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let queue = args
                    .get("variantOperationQueue")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                self.edit_state(Some(session_id), &id, meta, variant_input, queue);
            }
            "loadState" => {
                let state_id = args
                    .get("stateID")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let variant_id = match args.get("variantID") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => "0".to_string(),
                };
                let link_source = args
                    .get("linkSourceStateID")
                    .and_then(Value::as_str)
                    .map(String::from);
                let delay = args
                    .get("delayForGameStartRoutine")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.load_state_local(
                    Some(session_id),
                    &state_id,
                    &variant_id,
                    link_source.as_deref(),
                    delay,
                );
            }
            "mouse" => self.mouse_move(session_id, args),
            "playerColor" => {
                if let (Some(p), Some(c)) = (
                    args.get("player").and_then(Value::as_str),
                    args.get("color").and_then(Value::as_str),
                ) {
                    self.recolor_player(p, c);
                }
            }
            "removeLocalPlayer" => {
                if let Some(p) = args.get("player").and_then(Value::as_str) {
                    self.remove_local_player(p);
                }
            }
            "removeState" => {
                if let Some(id) = args.as_str() {
                    self.remove_state(id);
                }
            }
            "rename" => {
                let old_name = args
                    .get("oldName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let new_name = args
                    .get("newName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let update_widgets = args
                    .get("updateWidgets")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let target_sid = args.get("sessionID").and_then(Value::as_u64);
                self.rename_player(&old_name, &new_name, update_widgets, target_sid);
            }
            "saveState" => {
                let players_label = args
                    .get("players")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let update_current = args
                    .get("updateCurrentSave")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Err(msg) = self.save_state(&players_label, update_current) {
                    if let Some(p) = self.player_mut(session_id) {
                        p.send_error(404, &msg);
                    }
                }
            }
            "setGameSettings" => {
                if let Some(gs) = args.as_object() {
                    self.set_game_settings(Some(session_id), gs.clone());
                }
            }
            "toggleStateStar" => {
                if let Some(pl_name) = args.as_str() {
                    self.toggle_state_star(pl_name);
                }
            }
            "trace" => {
                let name = self
                    .players
                    .iter()
                    .find(|p| p.session_id == session_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                let is_enable = args.get("type").and_then(Value::as_str) == Some("enable");
                if self.trace_is_enabled() || is_enable {
                    let mut payload = if let Some(obj) = args.as_object() {
                        obj.clone()
                    } else {
                        let mut m = Map::new();
                        m.insert("value".to_string(), args);
                        m
                    };
                    payload.insert("player".to_string(), Value::String(name));
                    self.trace("client", Value::Object(payload));
                }
            }
            "requestInput" => self.request_input(session_id, &args),
            "inputResult" => self.input_result(session_id, &args),
            "abortInput" => self.abort_input(session_id, &args),
            "cancelInput" => self.cancel_input(&args),
            "inputBlock" => self.input_block(session_id, &args),
            "inputBlockAnswered" => self.input_block_answered(session_id, &args),
            "addStateToPublicLibrary" => {
                if let Err((code, msg)) = self.add_state_to_public_library(&args) {
                    if let Some(p) = self.player_mut(session_id) {
                        p.send_error(code, &msg);
                    }
                }
            }
            "moveStateWithinPublicLibrary" => self.move_state_within_public_library(&args),
            "unlinkState" | "setRedirect" => {
                // Phase 4 adds outbound HTTP (reqwest) for remote link unlinking and server-to-server redirects.
                if let Some(p) = self.player_mut(session_id) {
                    p.send_error(
                        501,
                        &format!("{func} requires remote HTTP client (Phase 4)."),
                    );
                }
            }
            "enableTrace" => {
                // PARITY: client/js/connection.js sends `enableTrace` on `?trace`, ignored in Player.messageReceived.
            }
            _ => {}
        }
    }

    /// Mirrors `Player.receiveDelta()` conflict detection + `Room.receiveDelta()`.
    fn handle_client_delta(&mut self, session_id: u64, delta: Value) {
        let Some(p_idx) = self.players.iter().position(|p| p.session_id == session_id) else {
            return;
        };

        if self.players[p_idx].waiting_for_state_confirmation {
            let name = self.players[p_idx].name.clone();
            self.trace(
                "receiveDelta",
                json!({ "player": name, "status": "waitingForStateConfirmation", "delta": delta }),
            );
            return;
        }

        let Some(delta_s) = delta.get("s").and_then(Value::as_object) else {
            return;
        };
        let delta_id = delta.get("id").and_then(Value::as_u64).unwrap_or(0);
        let latest_other = self.players[p_idx].latest_delta_id_by_other;

        // 1. Conflict check against deltas sent to this player after delta.id.
        if delta_id < latest_other {
            let conflicts = self.players[p_idx].possibly_conflicting_deltas.clone();
            let p_name = self.players[p_idx].name.clone();
            for conflict_delta in &conflicts {
                let c_id = conflict_delta
                    .get("id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if c_id <= delta_id {
                    continue;
                }
                let Some(c_s) = conflict_delta.get("s").and_then(Value::as_object) else {
                    continue;
                };

                for (widget_id, w_val) in delta_s {
                    if let Some(cw_val) = c_s.get(widget_id) {
                        if w_val.is_null() && cw_val.is_null() {
                            continue;
                        }
                        if w_val.is_null() || cw_val.is_null() {
                            self.trigger_conflict(
                                session_id,
                                &p_name,
                                &delta,
                                conflict_delta,
                                widget_id,
                                "<deletion>",
                            );
                            return;
                        }
                        if let (Some(w_obj), Some(cw_obj)) = (w_val.as_object(), cw_val.as_object())
                        {
                            for (key, prop_val) in w_obj {
                                if let Some(c_prop_val) = cw_obj.get(key) {
                                    if prop_val != c_prop_val {
                                        self.trigger_conflict(
                                            session_id,
                                            &p_name,
                                            &delta,
                                            conflict_delta,
                                            widget_id,
                                            key,
                                        );
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    for key in ["parent", "deck"] {
                        if let Some(ref_id) = w_val
                            .as_object()
                            .and_then(|o| o.get(key))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if c_s.get(ref_id).is_some_and(Value::is_null) {
                                self.trigger_conflict(
                                    session_id,
                                    &p_name,
                                    &delta,
                                    conflict_delta,
                                    widget_id,
                                    &format!("<{key}Deletion>"),
                                );
                                return;
                            }
                        }
                        if w_val.is_null() {
                            for cw_val in c_s.values() {
                                if cw_val
                                    .as_object()
                                    .and_then(|o| o.get(key))
                                    .and_then(Value::as_str)
                                    == Some(widget_id.as_str())
                                {
                                    self.trigger_conflict(
                                        session_id,
                                        &p_name,
                                        &delta,
                                        conflict_delta,
                                        widget_id,
                                        &format!("<{key}Deletion>"),
                                    );
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Missing-widget modification guard.
        for (widget_id, w_val) in delta_s {
            let exists = self.state.contains_key(widget_id);
            let is_non_null = !w_val.is_null() && js_truthy(Some(w_val));
            let has_id = js_truthy(w_val.as_object().and_then(|o| o.get("id")));
            if !exists && is_non_null && !has_id {
                self.players[p_idx].waiting_for_state_confirmation = true;
                let p_name = self.players[p_idx].name.clone();
                self.receive_invalid_delta(session_id, &p_name, widget_id, "<modification>");
                return;
            }
        }

        self.players[p_idx].possibly_conflicting_deltas.clear();
        self.apply_and_broadcast_delta(Some(session_id), delta);
    }

    fn trigger_conflict(
        &mut self,
        session_id: u64,
        player_name: &str,
        delta: &Value,
        conflict_delta: &Value,
        widget_id: &str,
        key: &str,
    ) {
        self.trace(
            "receiveDelta",
            json!({
                "player": player_name,
                "status": "conflict",
                "delta": delta,
                "conflictDelta": conflict_delta,
                "widgetID": widget_id,
                "key": key
            }),
        );
        if let Some(p) = self.player_mut(session_id) {
            p.waiting_for_state_confirmation = true;
        }
        self.receive_invalid_delta(session_id, player_name, widget_id, key);
    }

    fn receive_invalid_delta(
        &mut self,
        session_id: u64,
        player_name: &str,
        widget_id: &str,
        property: &str,
    ) {
        logging::log(&format!(
            "WARNING: received conflicting delta data for property {property} of widget {widget_id} from player {player_name} in room {} - sending game state at {}",
            self.id, self.delta_id
        ));

        let mut server_delta_s = Map::new();
        let mut changed = false;
        let shadows: Vec<(String, Option<String>)> = self
            .state
            .iter()
            .filter_map(|(wid, w)| {
                let obj = w.as_object()?;
                if obj.get("dropShadowOwner").and_then(Value::as_str) == Some(player_name) {
                    let cloned_from = obj
                        .get("clonedFrom")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    Some((wid.clone(), cloned_from))
                } else {
                    None
                }
            })
            .collect();

        for (shadow_id, cloned_from) in shadows {
            server_delta_s.insert(shadow_id, Value::Null);
            if let Some(cf) = cloned_from {
                server_delta_s.insert(cf, json!({ "dropShadowWidget": null }));
            }
            changed = true;
        }
        if changed {
            self.apply_and_broadcast_delta(Some(session_id), json!({ "s": server_delta_s }));
        }

        self.delta_id += 1;
        let d_id = self.delta_id;
        self.meta_mut()
            .insert("deltaID".to_string(), Value::from(d_id));
        self.bump_state_epoch();
        let caps = self
            .players
            .iter()
            .find(|p| p.session_id == session_id)
            .map(|p| p.caps)
            .unwrap_or_default();
        let state_payload = self.state_payload_for_caps(caps);
        if let Some(p) = self.player_mut(session_id) {
            p.send("state", state_payload);
        }
    }

    pub fn apply_and_broadcast_delta(&mut self, sender_session: Option<u64>, mut delta: Value) {
        if let Some(delta_s) = delta.get("s").and_then(Value::as_object) {
            for (widget_id, w_val) in delta_s {
                if w_val.is_null() {
                    self.state.shift_remove(widget_id);
                } else if !self.state.contains_key(widget_id) {
                    self.state.insert(widget_id.clone(), w_val.clone());
                } else if let (Some(existing), Some(patch)) = (
                    self.state.get_mut(widget_id).and_then(Value::as_object_mut),
                    w_val.as_object(),
                ) {
                    for (prop, val) in patch {
                        if val.is_null() {
                            existing.shift_remove(prop);
                        } else {
                            existing.insert(prop.clone(), val.clone());
                        }
                    }
                }
            }
        }

        self.delta_id += 1;
        let new_id = self.delta_id;
        let delta_send_id = delta.as_object_mut().and_then(|obj| {
            obj.insert("id".to_string(), Value::from(new_id));
            let sid = obj.get("deltaSendId").cloned();
            if js_truthy(sid.as_ref()) {
                obj.shift_remove("deltaSendId");
                sid
            } else {
                None
            }
        });

        if let (Some(sid), Some(confirm_id)) = (sender_session, delta_send_id) {
            if let Some(p) = self.player_mut(sid) {
                p.send("deltaConfirm", json!({ "id": confirm_id }));
            }
        }

        if sender_session.is_some() && self.waiting_for_delta_from == sender_session {
            self.waiting_for_delta_from = None;
            self.bump_state_epoch();
            self.broadcast_state(sender_session);
            self.send_meta_update();
        } else {
            self.push_delta_history(new_id, &delta);
            self.broadcast("delta", delta, sender_session);
        }
    }

    fn mouse_move(&mut self, session_id: u64, mouse_state: Value) {
        let Some(name) = self
            .players
            .iter()
            .find(|p| p.session_id == session_id)
            .map(|p| p.name.clone())
        else {
            return;
        };
        self.last_mouse_state
            .insert(session_id, mouse_state.clone());
        // Skip echoing back to the sending session; clients unconditionally discard their own mouse packets.
        self.broadcast(
            "mouse",
            json!({ "player": name, "mouseState": mouse_state }),
            Some(session_id),
        );
    }

    fn play_audio(&mut self, args: Value) {
        let targets = args.get("players").and_then(Value::as_array);
        let send_all = targets.is_none_or(Vec::is_empty);
        let target_names: HashSet<String> = targets
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        for player in &mut self.players {
            if send_all || target_names.contains(&player.name) {
                player.send("audio", args.clone());
            }
        }
    }

    fn add_local_player(&mut self, raw_name: &str) {
        let name = raw_name.trim();
        if name.is_empty() {
            return;
        }
        let exists = self
            .meta()
            .and_then(|m| m.get("players"))
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(name));
        if exists {
            return;
        }
        let color = self.new_player_color();
        self.ensure_meta_map("players")
            .insert(name.to_string(), Value::String(color));
        self.send_meta_update();
    }

    fn remove_local_player(&mut self, name: &str) {
        if self.players.iter().any(|p| p.name == name) {
            return;
        }
        self.ensure_meta_map("players").shift_remove(name);
        self.send_meta_update();
    }

    fn recolor_player(&mut self, player_name: &str, new_color: &str) {
        self.ensure_meta_map("players").insert(
            player_name.to_string(),
            Value::String(new_color.to_string()),
        );
        self.send_meta_update();
    }

    fn rename_player(
        &mut self,
        old_name: &str,
        raw_new_name: &str,
        update_widgets: bool,
        target_session_id: Option<u64>,
    ) {
        let new_name = raw_new_name.trim();
        if old_name == new_name || new_name.is_empty() {
            return;
        }

        let matching_indices: Vec<usize> = self
            .players
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.name == old_name && target_session_id.is_none_or(|sid| p.session_id == sid)
            })
            .map(|(i, _)| i)
            .collect();

        if target_session_id.is_some() && matching_indices.is_empty() {
            return;
        }

        if self.players.iter().any(|p| p.name == new_name)
            && self.player_is_referenced_in_widgets(new_name)
        {
            return;
        }

        logging::log(&format!(
            "renaming player {old_name} to {new_name} in room {}",
            self.id
        ));

        let new_exists = self
            .meta()
            .and_then(|m| m.get("players"))
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(new_name));
        if !new_exists {
            let color_val = if target_session_id.is_none() {
                self.meta()
                    .and_then(|m| m.get("players"))
                    .and_then(|p| p.get(old_name))
                    .cloned()
                    .unwrap_or_else(|| Value::String(self.new_player_color()))
            } else {
                Value::String(self.new_player_color())
            };
            self.ensure_meta_map("players")
                .insert(new_name.to_string(), color_val);
        }

        for idx in matching_indices {
            self.players[idx].rename(new_name.to_string());
        }

        if target_session_id.is_none()
            || (old_name.starts_with("Guest")
                && !self.players.iter().any(|p| p.name == old_name)
                && !self.player_is_referenced_in_widgets(old_name))
        {
            self.ensure_meta_map("players").shift_remove(old_name);
        }

        if update_widgets {
            self.rename_player_in_widgets(old_name, new_name);
        }

        self.send_meta_update();
    }

    fn rename_player_in_widgets(&mut self, old_name: &str, new_name: &str) {
        let mut delta_s = Map::new();
        for (widget_id, widget) in &mut self.state {
            if widget_id == "_meta" {
                continue;
            }
            let Some(obj) = widget.as_object_mut() else {
                continue;
            };
            let mut changes = Map::new();
            for prop in ["owner", "player", "artist"] {
                match obj.get(prop) {
                    Some(Value::String(s)) if s == old_name => {
                        changes.insert(prop.to_string(), Value::String(new_name.to_string()));
                    }
                    Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some(old_name)) => {
                        let mut seen = HashSet::new();
                        let mut mapped = Vec::new();
                        for v in arr {
                            let item = if v.as_str() == Some(old_name) {
                                Value::String(new_name.to_string())
                            } else {
                                v.clone()
                            };
                            let key = serde_json::to_string(&item).unwrap_or_default();
                            if seen.insert(key) {
                                mapped.push(item);
                            }
                        }
                        changes.insert(prop.to_string(), Value::Array(mapped));
                    }
                    _ => {}
                }
            }
            if !changes.is_empty() {
                for (k, v) in &changes {
                    obj.insert(k.clone(), v.clone());
                }
                delta_s.insert(widget_id.clone(), Value::Object(changes));
            }
        }

        if !delta_s.is_empty() {
            self.delta_id += 1;
            let id = self.delta_id;
            let delta = json!({ "id": id, "s": delta_s });
            self.push_delta_history(id, &delta);
            self.broadcast("delta", delta, None);
        }
    }

    fn request_input(&mut self, from_session: u64, args: &Value) {
        let session_id = args
            .get("sessionID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let mut seen = HashSet::new();
        let requested: Vec<String> = args
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| seen.insert(*s))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let mut targets = Vec::with_capacity(requested.len());
        for name in &requested {
            match self.players.iter().find(|p| p.name == *name) {
                Some(p) => targets.push(InputTarget {
                    name: name.clone(),
                    session_id: p.session_id,
                }),
                None => {
                    if let Some(from) = self.player_mut(from_session) {
                        from.send(
                            "inputResult",
                            json!({ "sessionID": session_id, "cancelled": true }),
                        );
                    }
                    return;
                }
            }
        }

        let widget_id = args.get("widgetID").cloned().unwrap_or(Value::Null);
        let variables = args.get("variables").cloned().unwrap_or(Value::Null);
        let overlays_by_target = args.get("overlaysByTarget").and_then(Value::as_object);
        let default_overlay = args.get("overlay").cloned().unwrap_or(Value::Null);
        let collections_by_target = args.get("collectionsByTarget").and_then(Value::as_object);
        let default_collections = args.get("collections").cloned().unwrap_or(Value::Null);

        for target in &targets {
            let overlay = overlays_by_target
                .and_then(|m| m.get(&target.name))
                .cloned()
                .unwrap_or_else(|| default_overlay.clone());
            let collections = collections_by_target
                .and_then(|m| m.get(&target.name))
                .cloned()
                .unwrap_or_else(|| default_collections.clone());
            if let Some(p) = self.player_mut(target.session_id) {
                p.send(
                    "showInput",
                    json!({
                        "sessionID": session_id,
                        "widgetID": widget_id,
                        "overlay": overlay,
                        "variables": variables,
                        "collections": collections
                    }),
                );
            }
        }

        self.input_requests.insert(
            session_id,
            InputRequest {
                from_session,
                remaining: targets,
            },
        );
    }

    fn input_result(&mut self, responder_session: u64, args: &Value) {
        let session_id = args
            .get("sessionID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cancelled = args
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let responder_fallback = self
            .players
            .iter()
            .find(|p| p.session_id == responder_session)
            .map(|p| p.name.clone())
            .unwrap_or_default();

        let (from_session, player_name, others_to_hide) = {
            let Some(req) = self.input_requests.get_mut(&session_id) else {
                return;
            };
            let target_name = req
                .remaining
                .iter()
                .find(|t| t.session_id == responder_session)
                .map(|t| t.name.clone())
                .unwrap_or(responder_fallback);
            req.remaining.retain(|t| t.session_id != responder_session);
            let hide = if cancelled {
                req.remaining.iter().map(|t| t.session_id).collect()
            } else {
                Vec::new()
            };
            (req.from_session, target_name, hide)
        };

        if let Some(from) = self.player_mut(from_session) {
            from.send(
                "inputResult",
                json!({
                    "sessionID": session_id,
                    "player": player_name,
                    "cancelled": args.get("cancelled").cloned().unwrap_or(Value::Bool(false)),
                    "variables": args.get("variables").cloned().unwrap_or(Value::Null),
                    "collections": args.get("collections").cloned().unwrap_or(Value::Null),
                }),
            );
        }

        if cancelled {
            for tid in others_to_hide {
                if let Some(p) = self.player_mut(tid) {
                    p.send("hideInput", json!({ "sessionID": session_id }));
                }
            }
            self.input_requests.remove(&session_id);
        } else {
            if self
                .input_requests
                .get(&session_id)
                .is_some_and(|r| r.remaining.is_empty())
            {
                self.input_requests.remove(&session_id);
            }
            self.remove_from_input_block(&session_id, &player_name);
        }
    }

    fn abort_input(&mut self, from_session: u64, args: &Value) {
        let session_id = args
            .get("sessionID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let should_abort = self
            .input_requests
            .get(&session_id)
            .is_some_and(|r| r.from_session == from_session);
        if !should_abort {
            return;
        }
        if let Some(req) = self.input_requests.remove(&session_id) {
            for t in req.remaining {
                if let Some(p) = self.player_mut(t.session_id) {
                    p.send("hideInput", json!({ "sessionID": session_id }));
                }
            }
        }
    }

    fn cancel_input(&mut self, args: &Value) {
        let block_id = args.get("blockID").and_then(Value::as_str).unwrap_or("");
        let Some(from_session) = self.input_blocks.get(block_id).map(|b| b.from_session) else {
            return;
        };
        if let Some(p) = self.player_mut(from_session) {
            p.send("inputCancelled", json!({ "sessionID": block_id }));
        }
    }

    fn input_block(&mut self, from_session: u64, args: &Value) {
        let block_id = args
            .get("blockID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let show = js_truthy(args.get("show"));
        if show {
            let waiting_for = args
                .get("waitingFor")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let header = args.get("header").cloned().unwrap_or(Value::Null);
            self.input_blocks.insert(
                block_id.clone(),
                InputBlock {
                    from_session,
                    header,
                    waiting_for,
                },
            );
            self.send_input_block(&block_id);
        } else {
            self.input_blocks.remove(&block_id);
            for p in &mut self.players {
                p.send("inputBlock", json!({ "blockID": block_id, "show": false }));
            }
        }
    }

    fn send_input_block(&mut self, block_id: &str) {
        let Some(block) = self.input_blocks.get(block_id) else {
            return;
        };
        let waiting = block.waiting_for.clone();
        let header = block.header.clone();
        for p in &mut self.players {
            if !waiting.contains(&p.name) {
                p.send(
                    "inputBlock",
                    json!({
                        "blockID": block_id,
                        "show": true,
                        "waitingFor": waiting,
                        "header": header
                    }),
                );
            }
        }
    }

    fn remove_from_input_block(&mut self, block_id: &str, name: &str) {
        let has_remaining = if let Some(block) = self.input_blocks.get_mut(block_id) {
            block.waiting_for.retain(|n| n != name);
            !block.waiting_for.is_empty()
        } else {
            false
        };
        if has_remaining {
            self.send_input_block(block_id);
        }
    }

    fn input_block_answered(&mut self, session_id: u64, args: &Value) {
        let block_id = args.get("sessionID").and_then(Value::as_str).unwrap_or("");
        let Some(name) = self
            .players
            .iter()
            .find(|p| p.session_id == session_id)
            .map(|p| p.name.clone())
        else {
            return;
        };
        self.remove_from_input_block(block_id, &name);
    }

    fn cleanup_input_for_player(&mut self, session_id: u64, player_name: &str) {
        let req_ids: Vec<String> = self.input_requests.keys().cloned().collect();
        for rid in req_ids {
            let action = self.input_requests.get(&rid).map(|r| {
                let is_from = r.from_session == session_id;
                let is_target = r.remaining.iter().any(|t| t.session_id == session_id);
                (is_from, is_target)
            });
            match action {
                Some((true, _)) => {
                    if let Some(req) = self.input_requests.remove(&rid) {
                        for t in req.remaining {
                            if let Some(p) = self.player_mut(t.session_id) {
                                p.send("hideInput", json!({ "sessionID": rid }));
                            }
                        }
                    }
                }
                Some((false, true)) => {
                    if let Some(req) = self.input_requests.remove(&rid) {
                        if let Some(from) = self.player_mut(req.from_session) {
                            from.send(
                                "inputResult",
                                json!({ "sessionID": rid, "player": player_name, "cancelled": true }),
                            );
                        }
                        for t in req.remaining {
                            if t.session_id != session_id {
                                if let Some(p) = self.player_mut(t.session_id) {
                                    p.send("hideInput", json!({ "sessionID": rid }));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let block_ids: Vec<String> = self
            .input_blocks
            .iter()
            .filter(|(_, b)| b.from_session == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for bid in block_ids {
            self.input_blocks.remove(&bid);
            for p in &mut self.players {
                p.send("inputBlock", json!({ "blockID": bid, "show": false }));
            }
        }
    }

    pub fn set_state(
        &mut self,
        mut new_state: Map<String, Value>,
        sender_session: Option<u64>,
        delay_for_game_start_routine: bool,
    ) {
        self.meta_mut().shift_remove("activeState");
        self.trace("setState", json!({ "state": new_state }));

        let old_meta = self.meta().cloned().unwrap_or_default();
        let mut game_settings = old_meta
            .get("gameSettings")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("legacyModes".to_string(), Value::Object(Map::new()));
                m
            });

        if new_state.contains_key("_meta") {
            let _ = updater::update_file(&mut new_state);
            game_settings = new_state
                .get("_meta")
                .and_then(|m| m.get("gameSettings"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = Map::new();
                    m.insert("legacyModes".to_string(), Value::Object(Map::new()));
                    m
                });
        }

        let _ = layout::normalize_game_settings(&mut game_settings);
        let mut merged_meta = old_meta;
        merged_meta.insert("gameSettings".to_string(), Value::Object(game_settings));
        new_state.insert("_meta".to_string(), Value::Object(merged_meta));
        self.state = new_state;
        self.bump_state_epoch();

        if delay_for_game_start_routine {
            let has_start_routine = self
                .state
                .values()
                .any(|w| js_truthy(w.as_object().and_then(|o| o.get("gameStartRoutine"))));
            if has_start_routine {
                self.waiting_for_delta_from = sender_session;
                if let Some(sid) = sender_session {
                    let caps = self
                        .players
                        .iter()
                        .find(|p| p.session_id == sid)
                        .map(|p| p.caps)
                        .unwrap_or_default();
                    let state_payload = self.state_payload_for_caps(caps);
                    if let Some(p) = self.player_mut(sid) {
                        p.send("state", state_payload);
                    }
                }
                return;
            }
        }

        self.broadcast_state(None);
        self.send_meta_update();
    }

    fn normalize_room_game_settings(&mut self, notify_session: Option<u64>) {
        let mut gs_opt = self
            .meta()
            .and_then(|m| m.get("gameSettings"))
            .and_then(Value::as_object)
            .cloned();
        if let Some(ref mut gs) = gs_opt {
            if let Some(err_msg) = layout::normalize_game_settings(gs) {
                if let Some(sid) = notify_session {
                    if let Some(p) = self.player_mut(sid) {
                        p.send("error", Value::String(err_msg));
                    }
                }
            }
            self.meta_mut()
                .insert("gameSettings".to_string(), Value::Object(gs.clone()));
        }
    }

    fn set_game_settings(
        &mut self,
        sender_session: Option<u64>,
        mut game_settings: Map<String, Value>,
    ) {
        let old_legacy = self
            .meta()
            .and_then(|m| m.get("gameSettings"))
            .and_then(|g| g.get("legacyModes"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let new_legacy = game_settings
            .get("legacyModes")
            .cloned()
            .unwrap_or_else(|| json!({}));

        if let Some(err_msg) = layout::normalize_game_settings(&mut game_settings) {
            if let Some(sid) = sender_session {
                if let Some(p) = self.player_mut(sid) {
                    p.send("error", Value::String(err_msg));
                }
            }
        }

        self.meta_mut()
            .insert("gameSettings".to_string(), Value::Object(game_settings));
        self.send_meta_update();

        let changed = serde_json::to_string(&old_legacy).unwrap_or_default()
            != serde_json::to_string(&new_legacy).unwrap_or_default();
        if changed {
            self.bump_state_epoch();
            self.broadcast_state(None);
        }
    }

    pub fn set_legacy_mode(&mut self, name: &str, value: &str) {
        let meta = self.meta_mut();
        let gs = meta
            .entry("gameSettings".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !gs.is_object() {
            *gs = Value::Object(Map::new());
        }
        if let Some(gs_obj) = gs.as_object_mut() {
            let lm = gs_obj
                .entry("legacyModes".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !lm.is_object() {
                *lm = Value::Object(Map::new());
            }
            if let Some(lm_obj) = lm.as_object_mut() {
                lm_obj.insert(name.to_string(), Value::Bool(value == "true"));
            }
        }
        self.bump_state_epoch();
        self.send_meta_update();
        self.broadcast_state(None);
    }

    pub fn toggle_state_star(&mut self, pl_name: &str) {
        let now_starred = {
            let starred = self.ensure_meta_map("starred");
            if js_truthy(starred.get(pl_name)) {
                starred.shift_remove(pl_name);
                false
            } else {
                starred.insert(pl_name.to_string(), Value::from(1));
                true
            }
        };

        let (stars, time_played, stats_version) =
            self.app.statistics.toggle_state_star(pl_name, now_starred);
        if let Some(states) = self
            .meta_mut()
            .get_mut("states")
            .and_then(Value::as_object_mut)
        {
            for st in states.values_mut() {
                if let Some(obj) = st.as_object_mut() {
                    if obj.get("publicLibrary").and_then(Value::as_str) == Some(pl_name) {
                        obj.insert("stars".to_string(), Value::from(stars));
                        obj.insert("timePlayed".to_string(), Value::from(time_played));
                    }
                }
            }
        }
        // Push lightweight plStats delta to plSplit clients before meta so they stay in sync without HTTP refetch.
        if self.players.iter().any(|p| p.caps.pl_split >= 1) {
            let delta = json!({
                "statsVersion": stats_version,
                "delta": {
                    pl_name: [stars, time_played]
                }
            });
            let encoded = OutboundMessage::new("plStats", delta);
            for player in &mut self.players {
                if player.caps.pl_split >= 1 {
                    player.send_encoded("plStats", None, encoded.clone());
                }
            }
        }
        self.send_meta_update();
    }

    pub fn load_state_local(
        &mut self,
        sender_session: Option<u64>,
        state_id: &str,
        variant_id: &str,
        link_source: Option<&str>,
        delay_for_game_start: bool,
    ) {
        let state_info = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .cloned();
        let Some(state_info_obj) = state_info.as_ref().and_then(Value::as_object) else {
            return;
        };
        let v_idx: usize = variant_id.parse().unwrap_or(0);
        let variant_info = state_info_obj
            .get("variants")
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(v_idx));

        if variant_info
            .and_then(|v| v.get("link"))
            .and_then(Value::as_str)
            .is_some()
        {
            if let Some(sid) = sender_session {
                if let Some(p) = self.player_mut(sid) {
                    p.send_error(
                        501,
                        "Loading remote linked states requires Phase 4 HTTP loader.",
                    );
                }
            }
            return;
        }

        let filename = self.variant_filename(state_id, variant_id);
        match fs::read(&filename).and_then(|b| {
            serde_json::from_slice::<Map<String, Value>>(&b).map_err(std::io::Error::other)
        }) {
            Ok(loaded) => {
                logging::log(&format!(
                    "loading room {} from {}",
                    self.id,
                    filename.display()
                ));
                self.set_state(loaded, sender_session, delay_for_game_start);
            }
            Err(err) => {
                let msg = format!("Error loading state:\n{err}");
                logging::log(&format!(
                    "loading room {} from {} FAILED: {msg}",
                    self.id,
                    filename.display()
                ));
                self.set_state(empty_room_state(), sender_session, false);
                if let Some(sid) = sender_session {
                    if let Some(p) = self.player_mut(sid) {
                        p.send("error", Value::String(msg));
                    }
                }
            }
        }

        let active = if link_source.is_some_and(|ls| ls != state_id) {
            json!({
                "linkStateID": link_source,
                "stateID": state_id,
                "variantID": v_idx
            })
        } else if js_truthy(state_info_obj.get("savePlayers"))
            && js_truthy(state_info_obj.get("saveLinkState"))
        {
            json!({
                "saveStateID": state_id,
                "stateID": state_info_obj.get("saveState").cloned().unwrap_or(Value::Null),
                "variantID": state_info_obj.get("saveVariant").cloned().unwrap_or(Value::Null),
                "linkStateID": state_info_obj.get("saveLinkState").cloned().unwrap_or(Value::Null),
            })
        } else if js_truthy(state_info_obj.get("savePlayers")) {
            json!({
                "saveStateID": state_id,
                "stateID": state_info_obj.get("saveState").cloned().unwrap_or(Value::Null),
                "variantID": state_info_obj.get("saveVariant").cloned().unwrap_or(Value::Null),
            })
        } else {
            json!({ "stateID": state_id, "variantID": v_idx })
        };

        self.meta_mut().insert("activeState".to_string(), active);
        self.send_meta_update();
    }

    fn move_file(&self, source: &PathBuf, target: &PathBuf) {
        if source == target {
            return;
        }
        if copy_file_atomic(source, target).is_ok() {
            let _ = fs::remove_file(source);
        }
    }

    fn edit_state(
        &mut self,
        _sender_session: Option<u64>,
        id: &str,
        meta: Map<String, Value>,
        variant_input: Map<String, Value>,
        queue: Vec<Value>,
    ) {
        let mut variants = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(id))
            .and_then(|st| st.get("variants"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let temp_variant_id = "--TEMP--";
        let rename_variant_file = |room: &Self, vars: &[Value], old_vid: &str, new_vid: &str| {
            let old_path = room.variant_filename(id, old_vid);
            let should_move = if old_vid == temp_variant_id {
                old_path.exists()
            } else {
                old_vid
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| vars.get(i))
                    .is_some_and(|v| !js_truthy(v.get("plStateID")) && !js_truthy(v.get("link")))
            };
            if should_move {
                room.move_file(&old_path, &room.variant_filename(id, new_vid));
            }
        };

        for op in queue {
            let Some(op_obj) = op.as_object() else {
                continue;
            };
            let kind = op_obj
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("");
            let vid = op_obj.get("variantID").and_then(Value::as_u64).unwrap_or(0) as usize;

            match kind {
                "create" | "save" => {
                    let suffix = op_obj
                        .get("filenameSuffix")
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    if TEMP_SUFFIX_RE.is_match(&suffix) {
                        let states_dir = self.app.config.directory("save").join("states");
                        for i in 0.. {
                            let src = states_dir
                                .join(format!("{}--TEMPSTATE--{suffix}--{i}.json", self.id));
                            if !src.exists() {
                                break;
                            }
                            let target_idx = if kind == "save" { vid } else { variants.len() };
                            self.move_file(
                                &src,
                                &self.variant_filename(id, &target_idx.to_string()),
                            );
                            if kind == "create" {
                                variants.push(Value::Object(Map::new()));
                            }
                        }
                    }
                }
                "newLink" => {
                    if let Some(v) = op_obj.get("variant").cloned() {
                        variants.push(v);
                    }
                }
                "up" if !variants.is_empty() && vid < variants.len() => {
                    if vid > 0 {
                        rename_variant_file(self, &variants, &vid.to_string(), temp_variant_id);
                        rename_variant_file(
                            self,
                            &variants,
                            &(vid - 1).to_string(),
                            &vid.to_string(),
                        );
                        rename_variant_file(
                            self,
                            &variants,
                            temp_variant_id,
                            &(vid - 1).to_string(),
                        );
                        let item = variants.remove(vid);
                        variants.insert(vid - 1, item);
                    } else {
                        rename_variant_file(self, &variants, "0", temp_variant_id);
                        for i in 1..variants.len() {
                            rename_variant_file(
                                self,
                                &variants,
                                &i.to_string(),
                                &(i - 1).to_string(),
                            );
                        }
                        let last = (variants.len() - 1).to_string();
                        rename_variant_file(self, &variants, temp_variant_id, &last);
                        let first = variants.remove(0);
                        variants.push(first);
                    }
                }
                "down" if !variants.is_empty() && vid < variants.len() => {
                    if vid < variants.len() - 1 {
                        rename_variant_file(self, &variants, &vid.to_string(), temp_variant_id);
                        rename_variant_file(
                            self,
                            &variants,
                            &(vid + 1).to_string(),
                            &vid.to_string(),
                        );
                        rename_variant_file(
                            self,
                            &variants,
                            temp_variant_id,
                            &(vid + 1).to_string(),
                        );
                        let item = variants.remove(vid);
                        variants.insert(vid + 1, item);
                    } else {
                        rename_variant_file(self, &variants, &vid.to_string(), temp_variant_id);
                        for i in (0..variants.len().saturating_sub(1)).rev() {
                            rename_variant_file(
                                self,
                                &variants,
                                &i.to_string(),
                                &(i + 1).to_string(),
                            );
                        }
                        rename_variant_file(self, &variants, temp_variant_id, "0");
                        if let Some(last) = variants.pop() {
                            variants.insert(0, last);
                        }
                    }
                }
                "delete" if vid < variants.len() => {
                    let is_linked = js_truthy(variants[vid].get("plStateID"))
                        || js_truthy(variants[vid].get("link"));
                    if !is_linked {
                        let _ = fs::remove_file(self.variant_filename(id, &vid.to_string()));
                    }
                    for i in (vid + 1)..variants.len() {
                        rename_variant_file(self, &variants, &i.to_string(), &(i - 1).to_string());
                    }
                    variants.remove(vid);
                }
                _ => {}
            }
        }

        if variants.is_empty() {
            self.remove_state(id);
            let still_exists = self
                .meta()
                .and_then(|m| m.get("states"))
                .and_then(Value::as_object)
                .is_some_and(|s| s.contains_key(id));
            if !still_exists {
                return;
            }
        }

        for (vid_str, patch) in variant_input {
            if let (Ok(idx), Some(patch_obj)) = (vid_str.parse::<usize>(), patch.as_object()) {
                if let Some(v_obj) = variants.get_mut(idx).and_then(Value::as_object_mut) {
                    for (k, v) in patch_obj {
                        v_obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }

        let mut merged_meta = meta;
        merged_meta.insert("variants".to_string(), Value::Array(variants));
        if let Some(st_obj) = self
            .ensure_meta_map("states")
            .entry(id.to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
        {
            for (k, v) in &merged_meta {
                st_obj.insert(k.clone(), v.clone());
            }
        }

        if id.starts_with("PL:") {
            self.write_public_library_meta_to_fs(id, &merged_meta);
        }

        self.send_meta_update();
    }

    pub fn remove_state(&mut self, state_id: &str) {
        let is_pl = state_id.starts_with("PL:");
        if is_pl
            && !self
                .app
                .config
                .get_bool_strict_js("allowPublicLibraryEdits")
        {
            return;
        }

        let variant_count = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .and_then(|st| st.get("variants"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);

        for i in 0..variant_count {
            let path = self.variant_filename(state_id, &i.to_string());
            if path.exists() {
                let _ = fs::remove_file(path);
            }
        }

        if is_pl {
            let first = self.variant_filename(state_id, "0");
            if let Some(dir) = first.parent() {
                let _ = fs::remove_dir_all(dir);
            }
            self.ensure_meta_map("states").shift_remove(state_id);
            self.notify_public_library_updated(None, None);
        } else {
            self.ensure_meta_map("states").shift_remove(state_id);
            self.send_meta_update();
        }
    }

    pub fn notify_public_library_updated(
        &self,
        old_state_id: Option<String>,
        new_state_id: Option<String>,
    ) {
        self.app.public_library.invalidate();
        self.app.config.invalidate_public_library_assets();
        let rooms = self.app.rooms.clone();
        logging::log(&format!(
            "The public library was edited in room {}. Reloading in every room...",
            self.id
        ));
        tokio::spawn(async move {
            rooms
                .reload_public_library_all(old_state_id, new_state_id)
                .await;
        });
    }

    fn save_state(&mut self, players_label: &str, update_current: bool) -> Result<(), String> {
        if update_current {
            let save_state_id = self
                .meta()
                .and_then(|m| m.get("activeState"))
                .and_then(|a| a.get("saveStateID"))
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(|| "No active save state.".to_string())?;
            if let Some(st) = self
                .ensure_meta_map("states")
                .get_mut(&save_state_id)
                .and_then(Value::as_object_mut)
            {
                st.insert("saveDate".to_string(), Value::from(now_ms()));
            }
            let copy = self.state.clone();
            self.write_state_to_fs(&save_state_id, "0", &copy);
            self.send_meta_update();
            return Ok(());
        }

        let new_id = random_base36(4);
        let active = self
            .meta()
            .and_then(|m| m.get("activeState"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let active_state_id = active
            .get("stateID")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_default();
        let active_variant_idx = active
            .get("variantID")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n as usize)
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0);
        let active_link_id = active
            .get("linkStateID")
            .and_then(Value::as_str)
            .map(String::from);
        let active_save_id = active
            .get("saveStateID")
            .and_then(Value::as_str)
            .map(String::from);

        let states_map = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(Value::as_object);
        let mut target_state: Option<Map<String, Value>> = None;
        for candidate in [
            active_save_id.as_deref(),
            Some(active_state_id.as_str()),
            active_link_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(st) = states_map
                .and_then(|m| m.get(candidate))
                .and_then(Value::as_object)
            {
                target_state = Some(st.clone());
            }
        }
        let Some(target) = target_state else {
            return Err("Could not find base state for saving the game.".to_string());
        };

        let target_players = target
            .get("variants")
            .and_then(Value::as_array)
            .and_then(|a| a.get(active_variant_idx))
            .and_then(|v| v.get("players"))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));

        let mut new_meta = target;
        new_meta.insert("saveState".to_string(), Value::String(active_state_id));
        new_meta.insert("saveVariant".to_string(), Value::from(active_variant_idx));
        if let Some(ls) = active_link_id {
            new_meta.insert("saveLinkState".to_string(), Value::String(ls));
        }
        new_meta.insert(
            "savePlayers".to_string(),
            Value::String(players_label.to_string()),
        );
        new_meta.insert("saveDate".to_string(), Value::from(now_ms()));
        Self::unset_metadata_for_writing(&mut new_meta, false);
        new_meta.insert(
            "variants".to_string(),
            json!([{ "variant": players_label, "players": target_players }]),
        );

        let snapshot = self.state.clone();
        self.write_state_to_fs(&new_id, "0", &snapshot);
        self.ensure_meta_map("states")
            .insert(new_id.clone(), Value::Object(new_meta));
        if let Some(active_mut) = self
            .meta_mut()
            .get_mut("activeState")
            .and_then(Value::as_object_mut)
        {
            active_mut.insert("saveStateID".to_string(), Value::String(new_id));
        }
        self.send_meta_update();
        Ok(())
    }

    fn add_state_to_public_library(
        &mut self,
        args: &Value,
    ) -> Result<(u16, String), (u16, String)> {
        if !self
            .app
            .config
            .get_bool_strict_js("allowPublicLibraryEdits")
        {
            return Ok((200, String::new()));
        }

        let (id, folder, category) = if let Some(s) = args.as_str() {
            (s.to_string(), "games".to_string(), "Games".to_string())
        } else {
            (
                args.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                args.get("library")
                    .and_then(Value::as_str)
                    .unwrap_or("games")
                    .to_string(),
                args.get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("Games")
                    .to_string(),
            )
        };

        let used_assets = self.get_asset_list_for_state(&id);
        for asset in &used_assets {
            if self.app.config.resolve_asset(asset).is_none() {
                return Err((
                    404,
                    format!(
                        "Could not find asset /assets/{asset} which is referenced in the state."
                    ),
                ));
            }
        }

        let Some(mut state_meta) = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(&id))
            .and_then(Value::as_object)
            .cloned()
        else {
            return Err((404, format!("State {id} does not exist.")));
        };

        let name = state_meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Unnamed");
        let sanitized = SANITIZE_PL_DIR_RE.replace_all(name, "_");
        let pl_rel = format!("{folder}/{sanitized}");
        let game_dir = self.app.config.directory("library").join(&pl_rel);
        let assets_dir = game_dir.join("assets");
        let _ = fs::create_dir_all(&assets_dir);

        state_meta.insert("publicLibrary".to_string(), Value::String(pl_rel));
        state_meta.insert("publicLibraryCategory".to_string(), Value::String(category));

        let variants = state_meta
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for (i, v) in variants.iter().enumerate() {
            let src_path = self.variant_filename(&id, &i.to_string());
            let Ok(raw) = fs::read(&src_path) else {
                continue;
            };
            let Ok(mut copy) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
                continue;
            };
            let mut info = state_meta.clone();
            if let Some(v_obj) = v.as_object() {
                for (k, val) in v_obj {
                    info.insert(k.clone(), val.clone());
                }
            }
            Self::unset_metadata_for_writing(&mut info, true);
            info.insert("lastUpdate".to_string(), Value::from(now_ms()));

            let version = copy
                .get("_meta")
                .and_then(|m| m.get("version"))
                .cloned()
                .unwrap_or_else(|| Value::from(updater::VERSION));
            let gs = copy
                .get("_meta")
                .and_then(|m| m.get("gameSettings"))
                .cloned();
            let mut new_meta = Map::new();
            new_meta.insert("version".to_string(), version);
            new_meta.insert("info".to_string(), Value::Object(info));
            if let Some(g) = gs {
                new_meta.insert("gameSettings".to_string(), g);
            }
            copy.insert("_meta".to_string(), Value::Object(new_meta));
            if let Ok(bytes) = serde_json::to_vec_pretty(&Value::Object(copy)) {
                let _ = write_file_atomic(&game_dir.join(format!("{i}.json")), &bytes);
            }
        }

        for asset in used_assets {
            if let Some(src) = self.app.config.resolve_asset(&asset) {
                let _ = copy_file_atomic(&src, &assets_dir.join(&asset));
            }
        }

        self.notify_public_library_updated(None, None);
        self.remove_state(&id);
        Ok((200, String::new()))
    }

    fn move_state_within_public_library(&mut self, args: &Value) {
        if !self
            .app
            .config
            .get_bool_strict_js("allowPublicLibraryEdits")
        {
            return;
        }
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let folder = args.get("newLibrary").and_then(Value::as_str).unwrap_or("");
        let category = args
            .get("newCategory")
            .and_then(Value::as_str)
            .unwrap_or("");

        let (old_pl, name) = {
            let Some(st) = self
                .meta()
                .and_then(|m| m.get("states"))
                .and_then(|s| s.get(id))
                .and_then(Value::as_object)
            else {
                return;
            };
            let Some(old_pl) = st.get("publicLibrary").and_then(Value::as_str) else {
                return;
            };
            if st.get("publicLibraryCategory").and_then(Value::as_str) == Some(category) {
                return;
            }
            let name = st
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (old_pl.to_string(), name)
        };

        let new_pl = format!("{folder}/{}", SANITIZE_PL_DIR_RE.replace_all(&name, "_"));
        if old_pl != new_pl {
            let lib_root = self.app.config.directory("library");
            let _ = fs::create_dir_all(lib_root.join(folder));
            let _ = fs::rename(lib_root.join(&old_pl), lib_root.join(&new_pl));
        }

        if let Some(st) = self
            .ensure_meta_map("states")
            .get_mut(id)
            .and_then(Value::as_object_mut)
        {
            st.insert("publicLibrary".to_string(), Value::String(new_pl));
            st.insert(
                "publicLibraryCategory".to_string(),
                Value::String(category.to_string()),
            );
        }
        let new_state_id = format!("PL:{folder}:{name}");
        self.notify_public_library_updated(Some(id.to_string()), Some(new_state_id));
    }

    fn write_public_library_meta_to_fs(&self, state_id: &str, meta: &Map<String, Value>) {
        if !self
            .app
            .config
            .get_bool_strict_js("allowPublicLibraryEdits")
        {
            return;
        }
        let Some(variants) = meta.get("variants").and_then(Value::as_array) else {
            return;
        };
        for (i, v) in variants.iter().enumerate() {
            let path = self.variant_filename(state_id, &i.to_string());
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            let Ok(mut state_val) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
                continue;
            };
            let mut info = meta.clone();
            if let Some(v_obj) = v.as_object() {
                for (k, val) in v_obj {
                    info.insert(k.clone(), val.clone());
                }
            }
            Self::unset_metadata_for_writing(&mut info, true);
            info.insert("lastUpdate".to_string(), Value::from(now_ms()));
            if let Some(m) = state_val.get_mut("_meta").and_then(Value::as_object_mut) {
                m.insert("info".to_string(), Value::Object(info));
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(&Value::Object(state_val)) {
                let _ = write_file_atomic(&path, &bytes);
            }
        }
        self.notify_public_library_updated(None, None);
    }

    fn get_asset_list_for_state(&self, state_id: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        let count = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .and_then(|st| st.get("variants"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        for i in 0..count {
            if let Ok(raw) = fs::read_to_string(self.variant_filename(state_id, &i.to_string())) {
                for m in ASSET_REF_RE.find_iter(&raw) {
                    if let Some(name) = m.as_str().split('/').nth(2) {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        out
    }

    pub fn unset_metadata_for_writing(meta: &mut Map<String, Value>, delete_variants: bool) {
        for key in [
            "id",
            "publicLibrary",
            "publicLibraryCategory",
            "starred",
            "stars",
            "timePlayed",
            "link",
        ] {
            meta.shift_remove(key);
        }
        if delete_variants {
            meta.shift_remove("variants");
        }
    }

    pub fn write_state_to_fs(&self, state_id: &str, variant_id: &str, state: &Map<String, Value>) {
        let mut copy = state.clone();
        let old_meta = copy.get("_meta").and_then(Value::as_object);
        let mut new_meta = Map::new();
        if let Some(v) = old_meta.and_then(|m| m.get("version")) {
            new_meta.insert("version".to_string(), v.clone());
        }
        if let Some(gs) = old_meta.and_then(|m| m.get("gameSettings")) {
            new_meta.insert("gameSettings".to_string(), gs.clone());
        }
        // Preserve `_meta.info` for Public Library files (they are the authoritative metadata source).
        if state_id.starts_with("PL:") {
            if let Some(info) = old_meta.and_then(|m| m.get("info")) {
                new_meta.insert("info".to_string(), info.clone());
            }
        }
        copy.insert("_meta".to_string(), Value::Object(new_meta));
        if let Ok(bytes) = serde_json::to_vec_pretty(&Value::Object(copy)) {
            let _ = write_file_atomic(&self.variant_filename(state_id, variant_id), &bytes);
        }
    }

    fn migrate_broken_save_without_version(&mut self) {
        let meta_version = self
            .meta()
            .and_then(|m| m.get("metaVersion"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if meta_version >= 2 {
            return;
        }
        self.meta_mut()
            .insert("metaVersion".to_string(), Value::from(2));
        let saves: Vec<(String, i64)> = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(Value::as_object)
            .map(|states| {
                states
                    .iter()
                    .filter(|(_, s)| js_truthy(s.get("savePlayers")))
                    .map(|(id, s)| {
                        (
                            id.clone(),
                            s.get("saveDate").and_then(Value::as_i64).unwrap_or(0),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (id, save_date) in saves {
            let path = self.variant_filename(&id, "0");
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            let Ok(mut content) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
                continue;
            };
            let has_version = content
                .get("_meta")
                .and_then(|m| m.get("version"))
                .is_some_and(|v| js_truthy(Some(v)));
            if !has_version {
                let guessed = if save_date >= 1_676_062_683_000 {
                    12
                } else if save_date >= 1_674_097_185_000 {
                    11
                } else if save_date >= 1_674_011_502_000 {
                    10
                } else if save_date >= 1_672_556_492_000 {
                    9
                } else {
                    8
                };
                content.insert("_meta".to_string(), json!({ "version": guessed }));
                logging::log(&format!(
                    "setting missing file version to {guessed} for {id} in room {}",
                    self.id
                ));
                self.write_state_to_fs(&id, "0", &content);
            }
        }
    }

    fn migrate_old_public_library_links(&mut self) {
        if js_truthy(self.meta().and_then(|m| m.get("metaVersion"))) {
            return;
        }
        let _ = self.ensure_meta_map("starred");

        let state_ids: Vec<String> = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(Value::as_object)
            .map(|s| s.keys().cloned().collect())
            .unwrap_or_default();

        for id in state_ids {
            let state_opt = self
                .meta()
                .and_then(|m| m.get("states"))
                .and_then(|s| s.get(&id))
                .and_then(Value::as_object)
                .cloned();
            let Some(st) = state_opt else {
                continue;
            };
            if let Some(link) = st.get("link").and_then(Value::as_str) {
                if let Some(caps) = OLD_PL_LINK_RE.captures(link) {
                    let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                    let name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    let target = if name == "JSON User Guide" {
                        "tutorials/JSON Editor User Guide".to_string()
                    } else if prefix == "Tutorial" {
                        format!("tutorials/{name}")
                    } else {
                        format!("games/{name}")
                    };
                    logging::log(&format!(
                        "migrating legacy link {target} in room {}",
                        self.id
                    ));
                }
            }
        }
        self.meta_mut()
            .insert("metaVersion".to_string(), Value::from(1));
    }

    fn remove_invalid_public_library_links(&mut self, sender_session: Option<u64>) {
        let states_snapshot = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        for (id, state_val) in &states_snapshot {
            let Some(st_obj) = state_val.as_object() else {
                continue;
            };
            let Some(variants) = st_obj.get("variants").and_then(Value::as_array) else {
                continue;
            };
            let mut ops = Vec::new();
            for (vid, variant) in variants.iter().enumerate() {
                if let Some(pl_state_id) = variant.get("plStateID").and_then(Value::as_str) {
                    let pl_vid = variant
                        .get("plVariantID")
                        .and_then(|v| {
                            v.as_u64()
                                .map(|n| n as usize)
                                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                        })
                        .unwrap_or(0);
                    let valid = states_snapshot
                        .get(pl_state_id)
                        .and_then(|s| s.get("variants"))
                        .and_then(Value::as_array)
                        .and_then(|a| a.get(pl_vid))
                        .is_some_and(|v| !v.is_null());
                    if !valid {
                        ops.push(json!({ "operation": "delete", "variantID": vid }));
                    }
                }
            }
            ops.reverse();
            if !ops.is_empty() {
                let mut var_input = Map::new();
                for (i, v) in variants.iter().enumerate() {
                    var_input.insert(i.to_string(), v.clone());
                }
                self.edit_state(sender_session, id, st_obj.clone(), var_input, ops);
            }
        }
    }

    fn remove_states_without_variants(&mut self, _sender_session: Option<u64>) {
        let to_remove: Vec<String> = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(Value::as_object)
            .map(|states| {
                states
                    .iter()
                    .filter(|(id, st)| {
                        !id.starts_with("PL:")
                            && st
                                .get("variants")
                                .and_then(Value::as_array)
                                .is_none_or(Vec::is_empty)
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();

        for id in to_remove {
            self.remove_state(&id);
        }
    }

    pub fn trace_is_enabled(&self) -> bool {
        js_truthy(self.meta().and_then(|m| m.get("tracingEnabled")))
    }

    fn set_trace_enabled(&mut self) {
        self.meta_mut()
            .insert("tracingEnabled".to_string(), Value::Bool(true));
        self.open_trace_file();
        self.broadcast("tracing", Value::String("enable".to_string()), None);
    }

    fn open_trace_file(&mut self) {
        let path =
            self.app
                .config
                .directory("save")
                .join(format!("{}-{}.trace", self.id, now_ms()));
        let _ = fs::write(&path, "[\n");
        logging::log(&format!(
            "tracing enabled for room {} to file {}",
            self.id,
            path.display()
        ));
        self.tracing_filename = Some(path);
        let snapshot = Value::Object(self.state.clone());
        self.trace("init", json!({ "initialState": snapshot }));
    }

    pub fn trace(&mut self, source: &str, mut payload: Value) {
        let is_enable =
            source == "client" && payload.get("type").and_then(Value::as_str) == Some("enable");
        if !self.trace_is_enabled() && is_enable {
            let initial = Value::Object(self.state.clone());
            self.set_trace_enabled();
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("initialState".to_string(), initial);
            }
        }

        if !self.trace_is_enabled() {
            return;
        }
        if self.tracing_filename.is_none() {
            self.open_trace_file();
        }
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("servertime".to_string(), Value::from(now_ms()));
            obj.insert("source".to_string(), Value::String(source.to_string()));
            obj.insert("serverDeltaID".to_string(), Value::from(self.delta_id));
        }
        if let Some(ref path) = self.tracing_filename {
            let suffix = if source == "unload" { "\n]" } else { ",\n" };
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                if let Ok(line) = serde_json::to_string(&payload) {
                    let _ = write!(file, "  {line}{suffix}");
                }
            }
        }
    }

    pub fn state_for_filesystem(&self) -> Option<Vec<u8>> {
        let mut copy = self.state.clone();
        if let Some(meta) = copy.get_mut("_meta").and_then(Value::as_object_mut) {
            if let Some(states) = meta.get_mut("states").and_then(Value::as_object_mut) {
                states.retain(|k, _| !k.starts_with("PL:"));
            }
        }
        serde_json::to_vec(&Value::Object(copy)).ok()
    }

    pub fn write_to_filesystem(&self) {
        self.write_coord.cancel_pending();
        let Some(filename) = self.room_filename() else {
            return;
        };
        if let Some(bytes) = self.state_for_filesystem() {
            if let Err(err) = write_file_atomic(&filename, &bytes) {
                logging::log(&format!(
                    "ERROR - failed writing room {} to disk: {err}",
                    self.id
                ));
            }
        }
    }

    pub fn update_time_statistics(&mut self) {
        if self.delta_id <= self.last_statistics_delta_id {
            return;
        }
        let pl_id = self.meta().and_then(|m| {
            let state_id = m.get("activeState")?.get("stateID")?.as_str()?;
            if !state_id.starts_with("PL") {
                return None;
            }
            m.get("states")?
                .get(state_id)?
                .get("publicLibrary")?
                .as_str()
                .map(String::from)
        });
        if let Some(pl) = pl_id {
            self.app
                .statistics
                .update_time_statistics(&pl, self.players.len());
            self.last_statistics_delta_id = self.delta_id;
        }
    }

    /// Persist non-empty rooms or delete empty room files on unload, closing any trace file.
    pub fn unload(&mut self) {
        self.write_coord.cancel_pending();
        let Some(filename) = self.room_filename() else {
            return;
        };

        let should_save = self.meta().is_some_and(|meta| {
            let non_pl_games = meta
                .get("states")
                .and_then(Value::as_object)
                .is_some_and(|s| s.keys().any(|k| !k.starts_with("PL:")));
            let has_starred = meta
                .get("starred")
                .and_then(Value::as_object)
                .is_some_and(|s| !s.is_empty());
            let has_redirect = js_truthy(meta.get("redirectTo"));
            let has_return = js_truthy(meta.get("returnServer"));
            self.state.len() > 1 || non_pl_games || has_starred || has_redirect || has_return
        });

        if should_save {
            logging::log(&format!("unloading room {}", self.id));
            self.write_to_filesystem();
        } else {
            logging::log(&format!("destroying room {}", self.id));
            if filename.exists() {
                let _ = fs::remove_file(&filename);
            }
        }
        self.trace("unload", json!({}));
    }

    pub fn get_asset_list_in_json(json_str: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for m in ASSET_REF_RE.find_iter(json_str) {
            let s = m.as_str().to_string();
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
        out
    }

    pub fn random_id(len: usize) -> String {
        random_base36(len)
    }

    pub fn current_ms() -> i64 {
        now_ms()
    }

    /// Build the `/state/{room}` HTTP response payload.
    pub fn http_state(&self, include_meta: bool) -> Value {
        let mut obj = self.state.clone();
        let old_meta = obj.shift_remove("_meta");
        if include_meta {
            let mut meta_out = Map::new();
            if let Some(m) = old_meta.as_ref().and_then(Value::as_object) {
                if let Some(v) = m.get("version") {
                    meta_out.insert("version".to_string(), v.clone());
                }
                if let Some(gs) = m.get("gameSettings") {
                    meta_out.insert("gameSettings".to_string(), gs.clone());
                }
            }
            obj.insert("_meta".to_string(), Value::Object(meta_out));
        }
        Value::Object(obj)
    }
}
