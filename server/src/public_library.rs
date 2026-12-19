use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use parking_lot::RwLock;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::logging;
use crate::statistics::Statistics;

static NUMBERED_JSON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\.json$").expect("valid numbered json regex"));
static FRENCH_CARD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|/)i/cards-default/([^/]+)\.svg$").expect("valid french card regex")
});
static NON_ALPHA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z]+").expect("valid slug regex"));

const CONTEXT_PROPERTIES: &[&str] = &[
    "id",
    "parent",
    "fixedParent",
    "owner",
    "x",
    "y",
    "z",
    "inheritFrom",
    "linkedToSeat",
    "onlyVisibleForSeat",
];

static STANDARD_FRENCH_CARDS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let mut set = HashSet::with_capacity(52);
    for suit in ['C', 'D', 'H', 'S'] {
        for rank in [
            'A', '2', '3', '4', '5', '6', '7', '8', '9', 'T', 'J', 'Q', 'K',
        ] {
            set.insert(format!("{rank}{suit}"));
        }
    }
    set
});

fn is_french_joker(name: &str) -> bool {
    matches!(name, "1J" | "2J" | "3J" | "4J")
}

fn card_type_values(val: &Value) -> Option<Vec<&Value>> {
    match val {
        Value::Object(map) => Some(map.values().collect()),
        // PARITY: JS Object.keys/Object.values also accept arrays (e.g. Found it!/0.json).
        Value::Array(arr) => Some(arr.iter().collect()),
        _ => None,
    }
}

fn is_standard_french_deck(deck: &Map<String, Value>) -> bool {
    let Some(card_types) = deck.get("cardTypes").and_then(card_type_values) else {
        return false;
    };
    if card_types.is_empty() {
        return false;
    }

    let mut cards = HashSet::new();
    for card_type in card_types {
        let Some(image) = card_type.get("image").and_then(Value::as_str) else {
            return false;
        };
        let Some(caps) = FRENCH_CARD_RE.captures(image) else {
            return false;
        };
        let card_name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if !is_french_joker(card_name) {
            cards.insert(card_name.to_string());
        }
    }

    cards.len() == STANDARD_FRENCH_CARDS.len()
        && STANDARD_FRENCH_CARDS.iter().all(|c| cards.contains(c))
}

fn without_context_properties(widget: &Value) -> Value {
    let Some(obj) = widget.as_object() else {
        return widget.clone();
    };
    let mut copy = obj.clone();
    for prop in CONTEXT_PROPERTIES {
        copy.shift_remove(*prop);
    }
    Value::Object(copy)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckIndexEntry {
    pub library: String,
    pub game: String,
    pub game_name: String,
    pub public_library: String,
    pub file: String,
    pub deck: String,
    pub card_count: usize,
    pub card_type_count: usize,
    pub face_count: usize,
    pub card_width: Value,
    pub card_height: Value,
    pub stars: i64,
    pub time_played: u64,
}

#[derive(Default)]
struct DeckCache {
    index: Vec<DeckIndexEntry>,
    sources: HashMap<String, PathBuf>,
}

/// Pre-serialized, content-hashed static Public Library catalog (without volatile stats).
pub struct StaticCatalog {
    pub pl_hash: String,
    pub games: Map<String, Value>,
    pub json: Bytes,
    pub json_gz: Bytes,
    pub json_br: Bytes,
}

fn build_static_catalog(config: &Config) -> Arc<StaticCatalog> {
    let mut games = scan_public_library(config);
    // Sort keys deterministically so identical libraries always produce the same plHash.
    let mut keys: Vec<String> = games.keys().cloned().collect();
    keys.sort();
    let mut sorted = Map::with_capacity(keys.len());
    for key in keys {
        if let Some(val) = games.shift_remove(&key) {
            sorted.insert(key, val);
        }
    }

    let hash_bytes = serde_json::to_vec(&sorted).unwrap_or_default();
    let pl_hash = hex::encode(Sha256::digest(&hash_bytes))[..16].to_string();
    let envelope = json!({
        "plHash": pl_hash,
        "games": sorted,
    });
    let plain_vec = serde_json::to_vec(&envelope).unwrap_or_else(|_| b"{}".to_vec());

    let mut gz_encoder = GzEncoder::new(Vec::new(), Compression::default());
    let _ = gz_encoder.write_all(&plain_vec);
    let gz_vec = gz_encoder.finish().unwrap_or_default();

    let mut br_vec = Vec::new();
    {
        let mut br_encoder = brotli::CompressorWriter::new(&mut br_vec, 4096, 6, 22);
        let _ = br_encoder.write_all(&plain_vec);
    }

    Arc::new(StaticCatalog {
        pl_hash,
        games: sorted,
        json: Bytes::from(plain_vec),
        json_gz: Bytes::from(gz_vec),
        json_br: Bytes::from(br_vec),
    })
}

/// Shared cache for public library game discovery (`Room.publicLibrary`) and the
/// lazy deck catalog (`server/librarydecks.mjs`).
pub struct PublicLibrary {
    catalog_cache: RwLock<Option<Arc<StaticCatalog>>>,
    decks_cache: RwLock<Option<DeckCache>>,
    decks_version: AtomicU64,
}

impl Default for PublicLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl PublicLibrary {
    pub fn new() -> Self {
        Self {
            catalog_cache: RwLock::new(None),
            decks_cache: RwLock::new(None),
            decks_version: AtomicU64::new(1),
        }
    }

    pub fn decks_cache_version(&self) -> u64 {
        self.decks_version.load(Ordering::Acquire)
    }

    pub fn invalidate(&self) {
        *self.catalog_cache.write() = None;
        *self.decks_cache.write() = None;
        self.decks_version.fetch_add(1, Ordering::Release);
    }

    pub fn invalidate_decks(&self) {
        *self.decks_cache.write() = None;
        self.decks_version.fetch_add(1, Ordering::Release);
    }

    /// Return the cached static catalog without scanning disk if already populated.
    pub fn try_get_static_catalog(&self) -> Option<Arc<StaticCatalog>> {
        self.catalog_cache.read().clone()
    }

    /// Return the static, content-hashed Public Library catalog (scanning lazily on cache miss).
    pub fn get_static_catalog(&self, config: &Config) -> Arc<StaticCatalog> {
        {
            let guard = self.catalog_cache.read();
            if let Some(cached) = guard.as_ref() {
                return cached.clone();
            }
        }
        let mut write_guard = self.catalog_cache.write();
        write_guard
            .get_or_insert_with(|| build_static_catalog(config))
            .clone()
    }

    /// Return the current content hash of the static Public Library catalog.
    pub fn current_pl_hash(&self, config: &Config) -> String {
        self.get_static_catalog(config).pl_hash.clone()
    }

    /// Return the public library games map enriched with live statistics.
    pub fn get_games(&self, config: &Config, stats: &Statistics) -> Map<String, Value> {
        let mut games = self.get_static_catalog(config).games.clone();
        stats.update_data_inside_states(&mut games);
        games
    }

    /// Look up a `PL:<category>:<slug>` share entry using the same slug rules as
    /// `Room.getStateDetails()` in `server/room.mjs`.
    pub fn find_game_by_pl_id(
        &self,
        config: &Config,
        stats: &Statistics,
        pl_id: &str,
    ) -> Option<(String, Value)> {
        let mut parts = pl_id.split(':');
        if parts.next()? != "PL" {
            return None;
        }
        let category = parts.next()?;
        let slug = parts.next()?;
        let prefix = format!("{category}/");

        let games = self.get_games(config, stats);
        for (id, state) in games {
            let Some(obj) = state.as_object() else {
                continue;
            };
            let Some(pl_path) = obj.get("publicLibrary").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = obj.get("name").and_then(Value::as_str) else {
                continue;
            };
            let computed = NON_ALPHA_RE
                .replace_all(name, "-")
                .to_ascii_lowercase()
                .trim_matches('-')
                .to_string();
            if pl_path.starts_with(&prefix) && computed == slug {
                let mut out = obj.clone();
                out.insert("id".to_string(), Value::String(id.clone()));
                return Some((id, Value::Object(out)));
            }
        }
        None
    }

    /// Return the deck catalog index enriched with live `stars` and `timePlayed`.
    pub fn get_deck_index(&self, config: &Config, stats: &Statistics) -> Vec<DeckIndexEntry> {
        let index = {
            let guard = self.decks_cache.read();
            if let Some(cache) = guard.as_ref() {
                cache.index.clone()
            } else {
                drop(guard);
                let mut write_guard = self.decks_cache.write();
                let cache = write_guard.get_or_insert_with(|| build_deck_cache(config));
                cache.index.clone()
            }
        };

        index
            .into_iter()
            .map(|mut entry| {
                let (stars, time_played) = stats.stars_and_time(&entry.public_library);
                entry.stars = stars;
                entry.time_played = time_played;
                entry
            })
            .collect()
    }

    /// Fetch a single deck (plus its cards) from the public library with context properties stripped.
    pub fn get_deck(
        &self,
        config: &Config,
        library: &str,
        game: &str,
        file: &str,
        deck_id: &str,
    ) -> Option<Value> {
        let key = format!("{library}/{game}/{file}/{deck_id}");
        let source = {
            let guard = self.decks_cache.read();
            if let Some(cache) = guard.as_ref() {
                cache.sources.get(&key).cloned()
            } else {
                drop(guard);
                let mut write_guard = self.decks_cache.write();
                let cache = write_guard.get_or_insert_with(|| build_deck_cache(config));
                cache.sources.get(&key).cloned()
            }
        }?;

        let raw = fs::read(&source).ok()?;
        let state: Value = serde_json::from_slice(&raw).ok()?;
        let state_obj = state.as_object()?;
        let deck_widget = state_obj.get(deck_id)?;
        if deck_widget.get("type").and_then(Value::as_str) != Some("deck") {
            return None;
        }

        let cards: Vec<Value> = state_obj
            .values()
            .filter(|w| {
                w.get("type").and_then(Value::as_str) == Some("card")
                    && w.get("deck").and_then(Value::as_str) == Some(deck_id)
            })
            .map(without_context_properties)
            .collect();

        let mut out = Map::new();
        out.insert("deck".to_string(), without_context_properties(deck_widget));
        out.insert("cards".to_string(), Value::Array(cards));
        Some(Value::Object(out))
    }
}

fn scan_public_library(config: &Config) -> Map<String, Value> {
    let mut library = Map::new();
    let lib_root = config.directory("library");
    for (sub_library, folder) in config.libraries() {
        let start = lib_root.join(&folder);
        scan_folder(&mut library, &sub_library, &folder, &start, "");
    }
    library
}

fn scan_folder(
    out: &mut Map<String, Value>,
    sub_library: &str,
    folder: &str,
    current_path: &Path,
    relative_path: &str,
) {
    let Ok(entries) = fs::read_dir(current_path) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(entry_name) = entry.file_name().into_string() else {
            continue;
        };
        let entry_path = entry.path();
        let entry_rel = if relative_path.is_empty() {
            entry_name.clone()
        } else {
            format!("{relative_path}/{entry_name}")
        };

        let mut has_json = false;
        let mut game_id: Option<String> = None;

        if let Ok(files) = fs::read_dir(&entry_path) {
            for file in files.flatten() {
                let Ok(file_name) = file.file_name().into_string() else {
                    continue;
                };
                if !NUMBERED_JSON_RE.is_match(&file_name) {
                    continue;
                }
                let file_path = file.path();
                let parsed: Result<Value, String> = fs::read(&file_path)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()));
                match parsed {
                    Ok(game_file) => {
                        let meta_info = game_file
                            .get("_meta")
                            .and_then(|m| m.get("info"))
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let name = meta_info
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&entry_name)
                            .to_string();
                        let id = game_id
                            .get_or_insert_with(|| format!("PL:{folder}:{name}"))
                            .clone();

                        if !out.contains_key(&id) {
                            let mut obj = Map::new();
                            obj.insert("name".to_string(), Value::String(name));
                            for (k, v) in &meta_info {
                                obj.insert(k.clone(), v.clone());
                            }
                            obj.insert(
                                "publicLibrary".to_string(),
                                Value::String(format!("{folder}/{entry_rel}")),
                            );
                            obj.insert(
                                "publicLibraryCategory".to_string(),
                                Value::String(sub_library.to_string()),
                            );
                            obj.insert("variants".to_string(), Value::Array(Vec::new()));
                            out.insert(id.clone(), Value::Object(obj));
                        }

                        let idx: usize = file_name
                            .strip_suffix(".json")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let mut variant = Map::new();
                        if let Some(v) = meta_info.get("players") {
                            variant.insert("players".to_string(), v.clone());
                        }
                        if let Some(v) = meta_info.get("language") {
                            variant.insert("language".to_string(), v.clone());
                        }
                        if let Some(v) = meta_info.get("variant") {
                            variant.insert("variant".to_string(), v.clone());
                        }
                        if let Some(v) = meta_info.get("variantImage") {
                            variant.insert("variantImage".to_string(), v.clone());
                        }
                        variant.insert(
                            "publicLibrary".to_string(),
                            Value::String(format!("{folder}/{entry_rel}/{file_name}")),
                        );

                        if let Some(variants) = out
                            .get_mut(&id)
                            .and_then(Value::as_object_mut)
                            .and_then(|o| o.get_mut("variants"))
                            .and_then(Value::as_array_mut)
                        {
                            if variants.len() <= idx {
                                variants.resize(idx + 1, Value::Null);
                            }
                            variants[idx] = Value::Object(variant);
                        }
                        has_json = true;
                    }
                    Err(e) => {
                        logging::log(&format!(
                            "WARNING: Could not load public library game {}/{file_name}: {e}",
                            entry_path.display()
                        ));
                    }
                }
            }
        }

        if !has_json {
            scan_folder(out, sub_library, folder, &entry_path, &entry_rel);
        }
    }
}

fn build_deck_cache(config: &Config) -> DeckCache {
    let mut index = Vec::new();
    let mut sources = HashMap::new();
    let lib_root = config.directory("library");

    for (_, library) in config.libraries() {
        let library_dir = lib_root.join(&library);
        if !library_dir.exists() {
            continue;
        }
        let Ok(game_rd) = fs::read_dir(&library_dir) else {
            continue;
        };
        let mut games: Vec<String> = game_rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        games.sort_by_key(|a| a.to_lowercase());

        for game in games {
            let game_dir = library_dir.join(&game);
            let Ok(file_rd) = fs::read_dir(&game_dir) else {
                continue;
            };
            let mut files: Vec<String> = file_rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|f| NUMBERED_JSON_RE.is_match(f))
                .collect();
            files.sort_by_key(|f| {
                f.strip_suffix(".json")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
            });

            let mut seen_in_game = HashSet::new();

            for file in files {
                let file_path = game_dir.join(&file);
                let Ok(raw) = fs::read(&file_path) else {
                    continue;
                };
                let Ok(state) = serde_json::from_slice::<Value>(&raw) else {
                    logging::log(&format!(
                        "WARNING: Could not parse library file {library}/{game}/{file} while building the deck catalog."
                    ));
                    continue;
                };
                let Some(state_obj) = state.as_object() else {
                    continue;
                };

                let info = state_obj
                    .get("_meta")
                    .and_then(|m| m.get("info"))
                    .and_then(Value::as_object);
                let game_name = info
                    .and_then(|i| i.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(&game)
                    .to_string();

                for (widget_id, widget) in state_obj {
                    if widget_id == "_meta" {
                        continue;
                    }
                    let Some(w_obj) = widget.as_object() else {
                        continue;
                    };
                    if w_obj.get("type").and_then(Value::as_str) != Some("deck") {
                        continue;
                    }
                    let Some(card_types_val) = w_obj.get("cardTypes") else {
                        continue;
                    };
                    let Some(card_types_len) = card_type_values(card_types_val).map(|v| v.len())
                    else {
                        continue;
                    };
                    if card_types_len == 0 || is_standard_french_deck(w_obj) {
                        continue;
                    }

                    let card_count = state_obj
                        .values()
                        .filter(|w| {
                            w.get("type").and_then(Value::as_str) == Some("card")
                                && w.get("deck").and_then(Value::as_str) == Some(widget_id.as_str())
                        })
                        .count();
                    if card_count == 0 {
                        continue;
                    }

                    let dup_key = serde_json::to_string(&Value::Array(vec![
                        w_obj.get("cardDefaults").cloned().unwrap_or(Value::Null),
                        card_types_val.clone(),
                        w_obj.get("faceTemplates").cloned().unwrap_or(Value::Null),
                    ]))
                    .unwrap_or_default();
                    if !seen_in_game.insert(dup_key) {
                        continue;
                    }

                    let card_defaults = w_obj.get("cardDefaults").and_then(Value::as_object);
                    let card_width = card_defaults
                        .and_then(|d| d.get("width"))
                        .filter(|v| !v.is_null() && v.as_f64() != Some(0.0))
                        .cloned()
                        .unwrap_or_else(|| Value::from(103));
                    let card_height = card_defaults
                        .and_then(|d| d.get("height"))
                        .filter(|v| !v.is_null() && v.as_f64() != Some(0.0))
                        .cloned()
                        .unwrap_or_else(|| Value::from(160));
                    let face_count = w_obj
                        .get("faceTemplates")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);

                    index.push(DeckIndexEntry {
                        library: library.clone(),
                        game: game.clone(),
                        game_name: game_name.clone(),
                        public_library: format!("{library}/{game}"),
                        file: file.clone(),
                        deck: widget_id.clone(),
                        card_count,
                        card_type_count: card_types_len,
                        face_count,
                        card_width,
                        card_height,
                        stars: 0,
                        time_played: 0,
                    });
                    sources.insert(
                        format!("{library}/{game}/{file}/{widget_id}"),
                        file_path.clone(),
                    );
                }
            }
        }
    }

    DeckCache { index, sources }
}
