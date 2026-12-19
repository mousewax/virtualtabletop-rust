pub mod pcio;
pub mod tts;

use std::collections::HashMap;
use std::fs;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rand::Rng;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::error::AppError;
use crate::file_writer::write_file_atomic;
use crate::updater;
use crate::zip_util;

pub const MAX_NESTED_ARCHIVE_BYTES: u64 = 104_857_600; // 100 MiB
pub const MAX_JSON_BYTES: u64 = 20_971_520; // 20 MiB
pub const MAX_ASSET_BYTES: u64 = 10_485_760; // 10 MiB

static TOP_LEVEL_JSON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^/]+\.json$").expect("valid top-level json regex"));
static NUMERIC_JSON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+)\.json$").expect("valid numeric json regex"));
static NESTED_ARCHIVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(vtt|pcio)$").expect("valid nested archive regex"));
static ASSET_ENTRY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/?assets").expect("valid asset entry regex"));

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LinkStatus {
    filename: String,
    time: i64,
    status: u16,
    etag: Option<String>,
}

static LINK_CACHE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn random_filename() -> String {
    let mut rng = rand::thread_rng();
    (0..6)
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

/// Content-addressed filename matching Node's `CRC32.buf(content) + '_' + content.length`.
pub fn asset_filename(content: &[u8]) -> String {
    format!("{}_{}", crc32fast::hash(content) as i32, content.len())
}

/// Persist an asset buffer into `<assets_dir>/<crc32>_<len>` if it does not already exist.
pub fn store_asset_if_missing(config: &Config, content: &[u8]) -> Result<String, AppError> {
    let name = asset_filename(content);
    if config.resolve_asset(&name).is_none() {
        let target = config.directory("assets").join(&name);
        write_file_atomic(&target, content)?;
    }
    Ok(name)
}

/// Read states from a `.vtt`, `.vttc`, `.pcio`, or TTS `.zip` archive buffer.
/// Mirrors `FileLoader.readStatesFromBuffer()` in `server/fileloader.mjs`.
pub async fn read_states_from_buffer(
    buffer: Vec<u8>,
    include_variant_name_list: bool,
    config: &Config,
    http: &reqwest::Client,
) -> Result<Map<String, Value>, AppError> {
    let entries = zip_util::list_entries(&buffer)
        .map_err(|e| AppError::user(404, format!("Invalid ZIP file: {e}")))?;

    if entries.contains_key("WorkshopUpload") {
        let variant = tts::from_zip(&buffer, http).await?;
        let mut out = Map::new();
        out.insert("TTS".to_string(), Value::Array(vec![variant]));
        return Ok(out);
    }

    if entries.contains_key("widgets.json") {
        let variant = pcio::convert_pcio(&buffer, config)?;
        let mut out = Map::new();
        out.insert("PCIO".to_string(), Value::Array(vec![variant]));
        return Ok(out);
    }

    let mut states = Map::new();
    for (filename, size) in &entries {
        if TOP_LEVEL_JSON_RE.is_match(filename) {
            let variants = read_variants_from_buffer(&buffer, config, http).await?;
            let mut out = Map::new();
            out.insert("VTT".to_string(), Value::Array(variants));
            if include_variant_name_list {
                let mut name_map = Map::new();
                let mut i = 0u64;
                for name in entries.keys() {
                    if TOP_LEVEL_JSON_RE.is_match(name) {
                        if let Some(stem) = name.strip_suffix(".json") {
                            name_map.insert(stem.to_string(), Value::from(i));
                            i += 1;
                        }
                    }
                }
                out.insert("_variantNameList".to_string(), Value::Object(name_map));
            }
            return Ok(out);
        }

        if NESTED_ARCHIVE_RE.is_match(filename) {
            if *size >= MAX_NESTED_ARCHIVE_BYTES {
                return Err(AppError::user(
                    403,
                    format!("{filename} is bigger than 100 MiB."),
                ));
            }
            let nested = zip_util::read_entry(&buffer, filename, MAX_NESTED_ARCHIVE_BYTES)
                .map_err(|e| AppError::user(403, e.to_string()))?;
            let variants = read_variants_from_buffer(&nested, config, http).await?;
            states.insert(filename.clone(), Value::Array(variants));
        }
    }

    if states.is_empty() {
        return Err(AppError::user(
            404,
            "Did not find any JSON files in the ZIP file.",
        ));
    }
    Ok(states)
}

async fn read_variants_from_buffer(
    buffer: &[u8],
    config: &Config,
    http: &reqwest::Client,
) -> Result<Vec<Value>, AppError> {
    let entries = zip_util::list_entries(buffer)
        .map_err(|e| AppError::user(404, format!("Invalid ZIP file: {e}")))?;

    if entries.keys().any(|f| f.contains("WorkshopUpload")) {
        return Ok(vec![tts::from_zip(buffer, http).await?]);
    }
    if entries.contains_key("widgets.json") {
        return Ok(vec![pcio::convert_pcio(buffer, config)?]);
    }

    let mut variants: Vec<Value> = Vec::new();
    for (filename, size) in &entries {
        if TOP_LEVEL_JSON_RE.is_match(filename) && filename != "asset-map.json" {
            if *size >= MAX_JSON_BYTES {
                return Err(AppError::user(
                    403,
                    format!("{filename} is bigger than 20 MiB."),
                ));
            }
            let raw = zip_util::read_string(buffer, filename, MAX_JSON_BYTES)
                .map_err(|e| AppError::user(403, e.to_string()))?;
            let variant: Value = serde_json::from_str(&raw)
                .map_err(|e| AppError::user(403, format!("Invalid JSON in {filename}: {e}")))?;
            let version = variant
                .get("_meta")
                .and_then(|m| m.get("version"))
                .and_then(Value::as_i64);
            match version {
                Some(v) if (0..=updater::VERSION).contains(&v) => {}
                other => {
                    let display = other
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "undefined".to_string());
                    return Err(AppError::user(
                        403,
                        format!(
                            "Found a valid JSON file but version {display} is not supported. Please update your server."
                        ),
                    ));
                }
            }

            if let Some(caps) = NUMERIC_JSON_RE.captures(filename) {
                let idx: usize = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if variants.len() <= idx {
                    variants.resize(idx + 1, Value::Null);
                }
                variants[idx] = variant;
            } else {
                variants.push(variant);
            }
        }

        if ASSET_ENTRY_RE.is_match(filename) && !filename.ends_with('/') {
            if *size >= MAX_ASSET_BYTES {
                return Err(AppError::user(
                    403,
                    format!("{filename} is bigger than 10 MiB."),
                ));
            }
            let content = zip_util::read_entry(buffer, filename, MAX_ASSET_BYTES)
                .map_err(|e| AppError::user(403, e.to_string()))?;
            store_asset_if_missing(config, &content)?;
        }
    }

    if variants.is_empty() {
        return Err(AppError::user(
            404,
            "Did not find any JSON files in the ZIP file.",
        ));
    }
    Ok(variants)
}

fn check_for_link_to_own_server(
    link: &str,
    config: &Config,
) -> Result<Option<Map<String, Value>>, AppError> {
    let save_dir = config.directory("save");
    let shares_path = save_dir.join("shares.json");
    if !shares_path.exists() {
        return Ok(None);
    }

    let external_url = config.get_str("externalURL");
    let Some(rest) = link.strip_prefix(&external_url) else {
        return Ok(None);
    };
    let mut parts = rest.trim_start_matches('/').split('/');
    let kind = parts.next().unwrap_or("");
    let share_id = parts.next().unwrap_or("");
    if !matches!(kind, "s" | "game") || share_id.len() != 8 {
        return Ok(None);
    }

    let shares: HashMap<String, String> =
        serde_json::from_slice(&fs::read(&shares_path)?).unwrap_or_default();
    let Some(target) = shares.get(&format!("/s/{share_id}")) else {
        return Ok(None);
    };
    let mut tokens = target.split('/');
    let _ = tokens.next();
    let _ = tokens.next();
    let Some(room_id) = tokens.next() else {
        return Ok(None);
    };
    let Some(state_id) = tokens.next() else {
        return Ok(None);
    };

    let room_path = save_dir.join("rooms").join(format!("{room_id}.json"));
    let room: Value = serde_json::from_slice(&fs::read(&room_path)?)?;
    let Some(state_meta) = room
        .get("_meta")
        .and_then(|m| m.get("states"))
        .and_then(|s| s.get(state_id))
        .and_then(Value::as_object)
    else {
        return Err(AppError::user(404, "The link target has been deleted."));
    };

    let mut vtt_variants = Vec::new();
    if let Some(variants) = state_meta.get("variants").and_then(Value::as_array) {
        for (i, variant) in variants.iter().enumerate() {
            let mut info = state_meta.clone();
            if let Some(v_obj) = variant.as_object() {
                for (k, val) in v_obj {
                    info.insert(k.clone(), val.clone());
                }
            }
            info.shift_remove("variants");

            let has_link_or_pl = variant
                .get("link")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || variant
                    .get("plStateID")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());

            if has_link_or_pl {
                let mut m = Map::new();
                m.insert(
                    "_meta".to_string(),
                    serde_json::json!({ "version": 8, "info": info }),
                );
                vtt_variants.push(Value::Object(m));
            } else {
                let st_path = save_dir
                    .join("states")
                    .join(format!("{room_id}-{state_id}-{i}.json"));
                let mut loaded: Map<String, Value> = serde_json::from_slice(&fs::read(&st_path)?)?;
                let ver = loaded
                    .get("_meta")
                    .and_then(|m| m.get("version"))
                    .cloned()
                    .unwrap_or_else(|| Value::from(updater::VERSION));
                let gs = loaded
                    .get("_meta")
                    .and_then(|m| m.get("gameSettings"))
                    .cloned();
                let mut new_meta = Map::new();
                new_meta.insert("version".to_string(), ver);
                new_meta.insert("info".to_string(), Value::Object(info));
                if let Some(g) = gs {
                    new_meta.insert("gameSettings".to_string(), g);
                }
                loaded.insert("_meta".to_string(), Value::Object(new_meta));
                vtt_variants.push(Value::Object(loaded));
            }
        }
    }

    let mut out = Map::new();
    out.insert("VTT".to_string(), Value::Array(vtt_variants));
    Ok(Some(out))
}

async fn download_link(
    raw_link: &str,
    config: &Config,
    http: &reqwest::Client,
) -> Result<String, AppError> {
    let link = raw_link.split('#').next().unwrap_or(raw_link).to_string();
    let save_dir = config.directory("save");
    let links_dir = save_dir.join("links");
    let index_path = save_dir.join("links.json");
    let _ = fs::create_dir_all(&links_dir);

    let (cached_filename, request_etag, skip_fetch) = {
        let _g = LINK_CACHE_LOCK.lock();
        let status_map: HashMap<String, LinkStatus> = fs::read(&index_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if let Some(entry) = status_map.get(&link) {
            let fresh = entry.etag.is_none() || entry.time > now_ms() - 2 * 60 * 60 * 1000;
            (entry.filename.clone(), entry.etag.clone(), fresh)
        } else {
            (random_filename(), None, false)
        }
    };

    if skip_fetch {
        return Ok(cached_filename);
    }

    let fetch_url = if link.contains("/game/") {
        let alt = link.replacen("/game/", "/s/", 1);
        tts::resolve_link(&alt, http)
            .await
            .unwrap_or_else(|_| link.clone())
    } else {
        tts::resolve_link(&link, http)
            .await
            .map_err(|e| AppError::user(404, format!("Failed to resolve link: {e}")))?
    };

    let mut req = http.get(&fetch_url);
    if let Some(ref etag) = request_etag {
        req = req.header("If-None-Match", etag);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AppError::user(404, format!("Failed to download link: {e}")))?;

    let status = resp.status().as_u16();
    let new_etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    if status != 304 {
        let content = resp
            .bytes()
            .await
            .map_err(|e| AppError::user(404, format!("Failed to read response body: {e}")))?
            .to_vec();

        let states = if tts::is_tts_link(&link).is_some() {
            tts::from_bson(&content, Some(&link), config, http).await?
        } else {
            read_states_from_buffer(content, true, config, http).await?
        };
        let serialized = serde_json::to_vec(&Value::Object(states))?;
        write_file_atomic(&links_dir.join(&cached_filename), &serialized)?;
    }

    {
        let _g = LINK_CACHE_LOCK.lock();
        let mut status_map: HashMap<String, LinkStatus> = fs::read(&index_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        status_map.insert(
            link,
            LinkStatus {
                filename: cached_filename.clone(),
                time: now_ms(),
                status,
                etag: if status == 304 {
                    request_etag
                } else {
                    new_etag
                },
            },
        );
        let bytes = serde_json::to_vec(&status_map)?;
        write_file_atomic(&index_path, &bytes)?;
    }

    Ok(cached_filename)
}

/// Read states from a remote URL (with 2-hour ETag cache) or self-hosted share URL.
pub async fn read_states_from_link(
    link_and_path: &str,
    include_variant_name_list: bool,
    config: &Config,
    http: &reqwest::Client,
) -> Result<Map<String, Value>, AppError> {
    let (link, fragment) = match link_and_path.split_once('#') {
        Some((l, f)) => (l, Some(f)),
        None => (link_and_path, None),
    };
    let mut path_parts: Vec<String> = fragment
        .map(|f| f.split('/').map(String::from).collect())
        .unwrap_or_default();

    let mut states = match check_for_link_to_own_server(link, config)? {
        Some(s) => s,
        None => {
            let filename = download_link(link, config, http).await?;
            let path = config.directory("save").join("links").join(filename);
            serde_json::from_slice(&fs::read(path)?)?
        }
    };

    if path_parts.is_empty() {
        if !include_variant_name_list {
            states.shift_remove("_variantNameList");
        }
        return Ok(states);
    }

    if !states.contains_key(&path_parts[0]) && states.len() == 1 {
        if let Some(only_key) = states.keys().next().cloned() {
            path_parts[0] = only_key;
        }
    }

    if path_parts.len() == 1 {
        let mut out = Map::new();
        if let Some(v) = states.get(&path_parts[0]).cloned() {
            out.insert(path_parts[0].clone(), v);
        }
        return Ok(out);
    }

    let mut out = Map::new();
    let mut inner = Map::new();
    let name_list = states.get("_variantNameList").and_then(Value::as_object);
    let stem = path_parts[1]
        .strip_suffix(".json")
        .unwrap_or(&path_parts[1]);
    let state_val = states.get(&path_parts[0]);

    let lookup_variant = |key: &str| -> Option<Value> {
        let st = state_val?;
        if let Some(arr) = st.as_array() {
            key.parse::<usize>().ok().and_then(|i| arr.get(i).cloned())
        } else {
            st.get(key).cloned()
        }
    };

    if let Some(idx_val) = name_list.and_then(|nl| nl.get(stem)) {
        let idx_str = idx_val.to_string();
        if let Some(v) = lookup_variant(&idx_str) {
            inner.insert(idx_str, v.clone());
            inner.insert(path_parts[1].clone(), v);
        }
    } else if let Some(v) = lookup_variant(&path_parts[1]) {
        inner.insert(path_parts[1].clone(), v);
    }

    out.insert(path_parts[0].clone(), Value::Object(inner));
    Ok(out)
}

/// Read a single variant object from a `url#state/variant` link.
pub async fn read_variant_from_link(
    link_and_path: &str,
    config: &Config,
    http: &reqwest::Client,
) -> Result<Map<String, Value>, AppError> {
    let (link, fragment) = link_and_path
        .split_once('#')
        .ok_or_else(|| AppError::user(400, "Linked variant missing fragment path."))?;
    let mut parts = fragment.split('/');
    let state_key = parts.next().unwrap_or("");
    let variant_key = parts.next().unwrap_or("0");

    let states = read_states_from_link(link, true, config, http).await?;
    let stem = variant_key.strip_suffix(".json").unwrap_or(variant_key);
    let resolved_key = states
        .get("_variantNameList")
        .and_then(|m| m.get(stem))
        .map(|v| v.to_string())
        .unwrap_or_else(|| variant_key.to_string());

    let state_container = states
        .get(state_key)
        .ok_or_else(|| AppError::user(404, "Variant state not found in link target."))?;
    let variant = if let Some(arr) = state_container.as_array() {
        resolved_key
            .parse::<usize>()
            .ok()
            .and_then(|i| arr.get(i))
            .cloned()
    } else {
        state_container.get(&resolved_key).cloned()
    };

    variant
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| AppError::user(404, "Variant not found in link target."))
}
