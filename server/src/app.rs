use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use dashmap::DashMap;
use parking_lot::RwLock;
use rand::Rng;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::bundle::Bundles;
use crate::config::Config;
use crate::crawlers::CrawlerMatcher;
use crate::emoji_variants::read_emoji_variants;
use crate::public_library::PublicLibrary;
use crate::room::RoomRegistry;
use crate::shares::SharedLinks;
use crate::statistics::Statistics;

/// Shared application state injected into Axum handlers.
pub struct AppState {
    pub config: Config,
    pub bundles: Bundles,
    pub statistics: Statistics,
    pub shared_links: SharedLinks,
    pub public_library: PublicLibrary,
    pub rooms: RoomRegistry,
    pub http_client: reqwest::Client,
    pub feedback_cooldowns: DashMap<String, Instant>,
    pub shutdown_notify: Arc<Notify>,
    pub custom_widgets: RwLock<Value>,
    pub custom_widgets_etag: RwLock<String>,
    pub emoji_variants: Vec<String>,
    pub emoji_variants_etag: String,
    pub crawlers: CrawlerMatcher,
    pub server_start: u64,
    next_session_id: AtomicU64,
}

impl AppState {
    pub fn initialize(config: Config) -> Result<Arc<Self>> {
        config.ensure_directories()?;
        let save_dir = config.directory("save");
        let bundles = Bundles::build_or_load(&config)?;
        let statistics = Statistics::load(&save_dir);
        let shared_links = SharedLinks::load(&save_dir);
        let public_library = PublicLibrary::new();
        let rooms = RoomRegistry::new();
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;

        let widgets_path = config.root().join("assets/widgets.json");
        let custom_widgets = fs::read(&widgets_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| json!({ "widgets": [], "groups": [] }));
        let custom_widgets_etag =
            crate::http::weak_etag(&serde_json::to_vec(&custom_widgets).unwrap_or_default());

        let emoji_variants = read_emoji_variants(&config.root().join("assets/noto-emoji"));
        let emoji_variants_etag =
            crate::http::weak_etag(&serde_json::to_vec(&emoji_variants).unwrap_or_default());
        let crawlers = CrawlerMatcher::load(config.root());
        let server_start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        Ok(Arc::new(Self {
            config,
            bundles,
            statistics,
            shared_links,
            public_library,
            rooms,
            http_client,
            feedback_cooldowns: DashMap::new(),
            shutdown_notify: Arc::new(Notify::new()),
            custom_widgets: RwLock::new(custom_widgets),
            custom_widgets_etag: RwLock::new(custom_widgets_etag),
            emoji_variants,
            emoji_variants_etag,
            crawlers,
            server_start,
            next_session_id: AtomicU64::new(1),
        }))
    }

    /// Monotonically increasing session ID across all WebSocket connections (starts at 1).
    pub fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Generate a 4-char base36 room ID that does not already exist on disk,
    /// matching `getEmptyRoomID()` in `server.mjs`.
    pub fn empty_room_id(&self) -> String {
        let rooms_dir = self.config.directory("save").join("rooms");
        let mut rng = rand::thread_rng();
        loop {
            let id: String = (0..4)
                .map(|_| {
                    let n: u8 = rng.gen_range(0..36);
                    if n < 10 {
                        (b'0' + n) as char
                    } else {
                        (b'a' + (n - 10)) as char
                    }
                })
                .collect();
            if !rooms_dir.join(format!("{id}.json")).exists() {
                return id;
            }
        }
    }
}
