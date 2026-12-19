use std::fs;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::AppError;
use crate::file_writer::{copy_file_atomic, write_file_atomic};
use crate::importers;
use crate::logging;
use crate::room::state::{DownloadPayload, RoomState};
use crate::zip_util;

static VALID_TEMP_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]{8}$").expect("valid temp id regex"));
static VARIANT_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#[^#/]+/[^#/]+").expect("valid variant link regex"));
static NON_ALPHA_SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z]+").expect("valid slug regex"));
static ASSET_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/assets/-?[0-9]+_[0-9]+").expect("valid asset ref regex"));

impl RoomState {
    /// Async WebSocket message entry point handling remote-IO events (`loadState`,
    /// `unlinkState`, `setRedirect`) and delegating synchronous events to `handle_message`.
    pub async fn handle_message_async(&mut self, session_id: u64, func: &str, args: Value) {
        match func {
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

                let remote_link = self
                    .meta()
                    .and_then(|m| m.get("states"))
                    .and_then(|s| s.get(&state_id))
                    .and_then(|st| st.get("variants"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(variant_id.parse::<usize>().unwrap_or(0)))
                    .and_then(|v| v.get("link"))
                    .and_then(Value::as_str)
                    .map(String::from);

                if let Some(link) = remote_link {
                    self.is_loading = true;
                    let res = importers::read_variant_from_link(
                        &link,
                        &self.app.config,
                        &self.app.http_client,
                    )
                    .await;
                    self.is_loading = false;
                    match res {
                        Ok(loaded) => {
                            logging::log(&format!("loading room {} from {link}", self.id));
                            self.set_state(loaded, Some(session_id), delay);
                        }
                        Err(err) => {
                            let msg = format!("Error loading state:\n{err}");
                            if let Some(p) = self.player_mut(session_id) {
                                p.send("error", Value::String(msg));
                            }
                        }
                    }
                    let v_idx: usize = variant_id.parse().unwrap_or(0);
                    let active = if link_source.as_deref().is_some_and(|ls| ls != state_id) {
                        json!({ "linkStateID": link_source, "stateID": state_id, "variantID": v_idx })
                    } else {
                        json!({ "stateID": state_id, "variantID": v_idx })
                    };
                    self.meta_mut().insert("activeState".to_string(), active);
                    self.send_meta_update();
                } else {
                    self.load_state_local(
                        Some(session_id),
                        &state_id,
                        &variant_id,
                        link_source.as_deref(),
                        delay,
                    );
                }
            }
            "unlinkState" => {
                if let Some(state_id) = args.as_str() {
                    if let Err(err) = self.unlink_state(state_id).await {
                        if let Some(p) = self.player_mut(session_id) {
                            p.send("error", Value::String(err.to_string()));
                        }
                    }
                }
            }
            "setRedirect" => {
                if let Some(target) = args.as_str() {
                    self.set_redirect(session_id, target).await;
                }
            }
            _ => self.handle_message(session_id, func, args),
        }
    }

    pub async fn add_share(&mut self, share_id: &str) -> Result<String, AppError> {
        if share_id.starts_with("PL:") {
            let mut parts = share_id.split(':');
            let _ = parts.next();
            let category = parts.next().unwrap_or("");
            let slug = parts.next().unwrap_or("");
            let prefix = format!("{category}/");
            let found = self
                .meta()
                .and_then(|m| m.get("states"))
                .and_then(Value::as_object)
                .and_then(|states| {
                    states.iter().find_map(|(id, st)| {
                        let pl = st.get("publicLibrary").and_then(Value::as_str)?;
                        let name = st.get("name").and_then(Value::as_str)?;
                        let computed = NON_ALPHA_SLUG_RE
                            .replace_all(name, "-")
                            .to_ascii_lowercase()
                            .trim_matches('-')
                            .to_string();
                        if pl.starts_with(&prefix) && computed == slug {
                            Some((id.clone(), pl.to_string()))
                        } else {
                            None
                        }
                    })
                })
                .ok_or_else(|| AppError::user(404, "Share not found."))?;
            let already_starred = self
                .meta()
                .and_then(|m| m.get("starred"))
                .and_then(|s| s.get(&found.1))
                .is_some();
            if !already_starred {
                self.toggle_state_star(&found.1);
            }
            Ok(found.0)
        } else {
            let link = format!(
                "{}/s/{share_id}/name.vtt",
                self.app.config.get_str("externalURL")
            );
            self.add_state(share_id, "link", link.into_bytes(), "", None)
                .await?;
            Ok(share_id.to_string())
        }
    }

    pub async fn create_temp_state(
        &self,
        temp_id: Option<&str>,
        file_content: Option<Vec<u8>>,
    ) -> Result<String, AppError> {
        if let Some(tid) = temp_id {
            if !VALID_TEMP_ID_RE.is_match(tid) {
                return Err(AppError::user(403, "Invalid temp state ID."));
            }
        }
        let suffix = temp_id
            .map(String::from)
            .unwrap_or_else(|| format!("{}{}", Self::current_ms(), Self::random_id(4)));

        let states: Map<String, Value> = match file_content {
            Some(buf) if !buf.is_empty() => {
                importers::read_states_from_buffer(
                    buf,
                    false,
                    &self.app.config,
                    &self.app.http_client,
                )
                .await?
            }
            _ => {
                let mut snap = self.state.clone();
                let ver = snap
                    .get("_meta")
                    .and_then(|m| m.get("version"))
                    .cloned()
                    .unwrap_or_else(|| Value::from(crate::updater::VERSION));
                let gs = snap
                    .get("_meta")
                    .and_then(|m| m.get("gameSettings"))
                    .cloned();
                let mut meta_out = Map::new();
                meta_out.insert("version".to_string(), ver);
                if let Some(g) = gs {
                    meta_out.insert("gameSettings".to_string(), g);
                }
                snap.insert("_meta".to_string(), Value::Object(meta_out));
                let mut m = Map::new();
                m.insert("VTT".to_string(), Value::Array(vec![Value::Object(snap)]));
                m
            }
        };

        let states_dir = self.app.config.directory("save").join("states");
        for state_val in states.values() {
            if let Some(arr) = state_val.as_array() {
                for (i, variant) in arr.iter().enumerate() {
                    let bytes = serde_json::to_vec(variant)?;
                    let path =
                        states_dir.join(format!("{}--TEMPSTATE--{suffix}--{i}.json", self.id));
                    write_file_atomic(&path, &bytes)?;
                }
            } else if let Some(obj) = state_val.as_object() {
                for (k, variant) in obj {
                    let bytes = serde_json::to_vec(variant)?;
                    let path =
                        states_dir.join(format!("{}--TEMPSTATE--{suffix}--{k}.json", self.id));
                    write_file_atomic(&path, &bytes)?;
                }
            }
        }

        Ok(suffix)
    }

    pub async fn add_state(
        &mut self,
        id: &str,
        kind: &str,
        src: Vec<u8>,
        src_name: &str,
        initial_add_as_variant: Option<&str>,
    ) -> Result<(), AppError> {
        let mut add_as_variant = initial_add_as_variant.is_some();
        let mut state_id = initial_add_as_variant.unwrap_or(id).to_string();

        let states: Map<String, Value> = match kind {
            "file" => {
                match importers::read_states_from_buffer(
                    src.clone(),
                    false,
                    &self.app.config,
                    &self.app.http_client,
                )
                .await
                {
                    Ok(s) => s,
                    Err(err) => {
                        logging::log(&format!("ERROR LOADING FILE: {err}"));
                        let err_path = self
                            .app
                            .config
                            .directory("save")
                            .join("errors")
                            .join(Self::random_id(4));
                        let _ = fs::write(err_path, &src);
                        return Err(AppError::user(404, "Unable to load and add the game."));
                    }
                }
            }
            "link" => {
                let link_str = String::from_utf8_lossy(&src).to_string();
                match importers::read_states_from_link(
                    &link_str,
                    false,
                    &self.app.config,
                    &self.app.http_client,
                )
                .await
                {
                    Ok(s) => s,
                    Err(err) => {
                        logging::log(&format!("ERROR LOADING FILE: {err}"));
                        return Err(AppError::user(404, "Unable to load and add the game."));
                    }
                }
            }
            _ => {
                let mut m = Map::new();
                m.insert(
                    "room".to_string(),
                    Value::Array(vec![Value::Object(self.state.clone())]),
                );
                m
            }
        };

        let link_str = if kind == "link" {
            String::from_utf8_lossy(&src).to_string()
        } else {
            String::new()
        };

        for (state_key, variants_val) in states {
            let variants_iter: Vec<(String, Value)> = match variants_val {
                Value::Array(arr) => arr
                    .into_iter()
                    .enumerate()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(i, v)| (i.to_string(), v))
                    .collect(),
                Value::Object(obj) => obj.into_iter().collect(),
                _ => continue,
            };

            for (v_key, variant) in variants_iter {
                let existing_len = self
                    .meta()
                    .and_then(|m| m.get("states"))
                    .and_then(|s| s.get(&state_id))
                    .and_then(|st| st.get("variants"))
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let new_vid = if add_as_variant {
                    existing_len.to_string()
                } else {
                    "0".to_string()
                };

                let base_name = if kind == "file" && !src_name.is_empty() {
                    src_name.replace(".pcio", "")
                } else {
                    "Unnamed".to_string()
                };

                let mut meta = Map::new();
                meta.insert("name".to_string(), Value::String(base_name));
                for k in [
                    "image",
                    "rules",
                    "bgg",
                    "year",
                    "mode",
                    "time",
                    "players",
                    "language",
                    "variant",
                    "link",
                    "attribution",
                ] {
                    meta.insert(k.to_string(), Value::String(String::new()));
                }
                if let Some(info) = variant
                    .get("_meta")
                    .and_then(|m| m.get("info"))
                    .and_then(Value::as_object)
                {
                    for (k, v) in info {
                        meta.insert(k.clone(), v.clone());
                    }
                }

                if state_id.starts_with("PL:") {
                    if self
                        .app
                        .config
                        .get_bool_strict_js("allowPublicLibraryEdits")
                    {
                        let path = self.variant_filename(&state_id, &new_vid);
                        if let Ok(bytes) = serde_json::to_vec_pretty(&variant) {
                            let _ = write_file_atomic(&path, &bytes);
                        }
                        self.notify_public_library_updated(None, None);
                    }
                    return Ok(());
                } else {
                    meta.shift_remove("publicLibrary");
                }

                let has_importer_temp = meta
                    .get("importerTemp")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());

                if kind != "link" || has_importer_temp {
                    if let Some(v_obj) = variant.as_object() {
                        self.write_state_to_fs(&state_id, &new_vid, v_obj);
                    }
                }

                let mut variant_meta = Map::new();
                for k in ["players", "language", "variant", "variantImage"] {
                    if let Some(val) = meta.get(k) {
                        variant_meta.insert(k.to_string(), val.clone());
                    }
                }
                if meta
                    .get("link")
                    .and_then(Value::as_str)
                    .is_some_and(|s| VARIANT_LINK_RE.is_match(s))
                {
                    if let Some(l) = meta.get("link") {
                        variant_meta.insert("link".to_string(), l.clone());
                    }
                }
                if meta.contains_key("plStateID") {
                    variant_meta.clear();
                    if let Some(ps) = meta.get("plStateID") {
                        variant_meta.insert("plStateID".to_string(), ps.clone());
                    }
                    if let Some(pv) = meta.get("plVariantID") {
                        variant_meta.insert("plVariantID".to_string(), pv.clone());
                    }
                }

                if kind == "link" && !has_importer_temp {
                    let base_link = link_str.split('#').next().unwrap_or(&link_str);
                    let state_link = format!("{base_link}#{state_key}");
                    meta.insert("link".to_string(), Value::String(state_link.clone()));
                    if !variant_meta.contains_key("link") && !variant_meta.contains_key("plStateID")
                    {
                        let v_link = format!("{state_link}/{v_key}");
                        variant_meta.insert("link".to_string(), Value::String(v_link.clone()));
                        if VARIANT_LINK_RE.is_match(&link_str) {
                            meta.insert("link".to_string(), Value::String(v_link));
                        }
                    }
                }

                for k in ["players", "language", "variant", "variantImage"] {
                    meta.shift_remove(k);
                }
                meta.insert("lastUpdate".to_string(), Value::from(Self::current_ms()));

                if let Some(imp) = meta.shift_remove("importerTemp") {
                    meta.insert("importer".to_string(), imp);
                }

                if add_as_variant && state_id != "__proto__" {
                    let st_entry = self
                        .ensure_meta_map("states")
                        .entry(state_id.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(st_obj) = st_entry.as_object_mut() {
                        let vars = st_obj
                            .entry("variants".to_string())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if let Some(arr) = vars.as_array_mut() {
                            arr.push(Value::Object(variant_meta));
                        }
                        if let Some(new_warnings) =
                            meta.get("importerWarnings").and_then(Value::as_array)
                        {
                            let existing = st_obj
                                .entry("importerWarnings".to_string())
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let Some(ex_arr) = existing.as_array_mut() {
                                for w in new_warnings {
                                    if !ex_arr.contains(w) {
                                        ex_arr.push(w.clone());
                                    }
                                }
                            }
                        }
                    }
                } else {
                    meta.insert(
                        "variants".to_string(),
                        Value::Array(vec![Value::Object(variant_meta)]),
                    );
                    self.ensure_meta_map("states")
                        .insert(state_id.clone(), Value::Object(meta));
                }

                add_as_variant = true;
                if kind == "state" {
                    self.meta_mut().insert(
                        "activeState".to_string(),
                        json!({ "stateID": state_id, "variantID": new_vid }),
                    );
                }
            }

            if initial_add_as_variant.is_none() {
                add_as_variant = false;
                state_id = Self::random_id(4);
            }
        }

        self.send_meta_update();
        Ok(())
    }

    pub async fn download(
        &self,
        state_id: Option<&str>,
        variant_id: Option<&str>,
    ) -> Result<DownloadPayload, AppError> {
        if state_id.is_none() && variant_id.is_none() {
            let state_ids: Vec<String> = self
                .meta()
                .and_then(|m| m.get("states"))
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();

            let mut files = Vec::new();
            for s_id in state_ids {
                if s_id.starts_with("PL:") {
                    continue;
                }
                if let Ok(payload) = self.download_single(&s_id, None).await {
                    files.push((payload.name, payload.content));
                }
            }
            let room_id = self.id.clone();
            let content = tokio::task::spawn_blocking(move || zip_util::create_zip(files, false))
                .await
                .map_err(|e| AppError::Internal(e.into()))??;

            return Ok(DownloadPayload {
                name: format!("{room_id}.vttc"),
                content_type: "application/zip",
                content,
            });
        }

        let sid = state_id.ok_or_else(|| AppError::user(404, "State does not exist."))?;
        self.download_single(sid, variant_id).await
    }

    async fn download_single(
        &self,
        state_id: &str,
        variant_id: Option<&str>,
    ) -> Result<DownloadPayload, AppError> {
        let s_meta = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|st| st.get(state_id))
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| AppError::user(404, format!("State {state_id} does not exist.")))?;

        let variants = s_meta
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let indices: Vec<usize> = match variant_id {
            Some(vid_str) => {
                let idx: usize = vid_str.parse().map_err(|_| {
                    AppError::user(404, format!("Variant {vid_str} does not exist."))
                })?;
                if idx >= variants.len() {
                    return Err(AppError::user(
                        404,
                        format!("Variant {vid_str} does not exist."),
                    ));
                }
                vec![idx]
            }
            None => (0..variants.len()).collect(),
        };

        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut added_assets = std::collections::HashSet::new();

        for idx in indices {
            let v = &variants[idx];
            let mut state_obj: Map<String, Value> =
                if let Some(link) = v.get("link").and_then(Value::as_str) {
                    importers::read_variant_from_link(link, &self.app.config, &self.app.http_client)
                        .await?
                } else {
                    let path = self.variant_filename(state_id, &idx.to_string());
                    let raw = fs::read(&path)?;
                    serde_json::from_slice(&raw)?
                };

            let mut info = s_meta.clone();
            if let Some(v_obj) = v.as_object() {
                for (k, val) in v_obj {
                    info.insert(k.clone(), val.clone());
                }
            }
            Self::unset_metadata_for_writing(&mut info, true);

            let ver = state_obj
                .get("_meta")
                .and_then(|m| m.get("version"))
                .cloned()
                .unwrap_or_else(|| Value::from(crate::updater::VERSION));
            let gs = state_obj
                .get("_meta")
                .and_then(|m| m.get("gameSettings"))
                .cloned();
            let mut new_meta = Map::new();
            new_meta.insert("version".to_string(), ver);
            new_meta.insert("info".to_string(), Value::Object(info));
            if let Some(g) = gs {
                new_meta.insert("gameSettings".to_string(), g);
            }
            state_obj.insert("_meta".to_string(), Value::Object(new_meta));

            let json_bytes = serde_json::to_vec_pretty(&Value::Object(state_obj))?;
            let json_str = String::from_utf8_lossy(&json_bytes);
            for asset in Self::get_asset_list_in_json(&json_str) {
                let asset_name = asset.strip_prefix("/assets/").unwrap_or(&asset);
                if added_assets.insert(asset_name.to_string()) {
                    if let Some(path) = self.app.config.resolve_asset(asset_name) {
                        if let Ok(bytes) = fs::read(path) {
                            files.push((format!("assets/{asset_name}"), bytes));
                        }
                    }
                }
            }
            files.push((format!("{idx}.json"), json_bytes));
        }

        let content = tokio::task::spawn_blocking(move || zip_util::create_zip(files, true))
            .await
            .map_err(|e| AppError::Internal(e.into()))??;

        let base_name = s_meta.get("name").and_then(Value::as_str).unwrap_or("game");
        let name = if let Some(players) = s_meta.get("savePlayers").and_then(Value::as_str) {
            let ms = s_meta.get("saveDate").and_then(Value::as_i64).unwrap_or(0);
            let dt = DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or_else(Utc::now);
            format!("{base_name} {} {players}.vtts", dt.format("%Y-%m-%d"))
        } else {
            format!("{base_name}.vtt")
        };

        Ok(DownloadPayload {
            name,
            content_type: "application/zip",
            content,
        })
    }

    pub fn save_current_state(&mut self, mode: &str, name: &str) {
        let active = self
            .meta()
            .and_then(|m| m.get("activeState"))
            .and_then(Value::as_object)
            .cloned();

        match mode {
            "activeVariant" => {
                if let Some(a) = active {
                    let sid = a.get("stateID").and_then(Value::as_str).unwrap_or("");
                    let vid = match a.get("variantID") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => "0".to_string(),
                    };
                    if sid.starts_with("PL:")
                        && !self
                            .app
                            .config
                            .get_bool_strict_js("allowPublicLibraryEdits")
                    {
                        return;
                    }
                    let mut meta = self.variant_meta_copy(sid, &vid);
                    self.save_current_state_write(sid, &vid, &mut meta, true);
                }
            }
            "addVariant" => {
                if let Some(a) = active {
                    let sid = a.get("stateID").and_then(Value::as_str).unwrap_or("");
                    let vid = match a.get("variantID") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => "0".to_string(),
                    };
                    if sid.starts_with("PL:")
                        && !self
                            .app
                            .config
                            .get_bool_strict_js("allowPublicLibraryEdits")
                    {
                        return;
                    }
                    let next_idx = self
                        .meta()
                        .and_then(|m| m.get("states"))
                        .and_then(|s| s.get(sid))
                        .and_then(|st| st.get("variants"))
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0)
                        .to_string();
                    let mut meta = self.variant_meta_copy(sid, &vid);
                    meta.insert("language".to_string(), Value::String(String::new()));
                    meta.insert("variant".to_string(), Value::String(String::new()));
                    meta.insert("players".to_string(), Value::String(String::new()));
                    self.save_current_state_write(sid, &next_idx, &mut meta, true);
                }
            }
            "addState" => {
                let mut meta = Map::new();
                meta.insert("name".to_string(), Value::String(name.to_string()));
                self.save_current_state_write(&Self::random_id(4), "0", &mut meta, true);
            }
            "quickSave" => {
                let next_idx = self
                    .meta()
                    .and_then(|m| m.get("states"))
                    .and_then(|s| s.get("quicksave"))
                    .and_then(|st| st.get("variants"))
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
                    .to_string();
                let mut meta = Map::new();
                meta.insert("name".to_string(), Value::String("Quicksave".to_string()));
                meta.insert(
                    "variant".to_string(),
                    Value::String(Utc::now().format("%Y-%m-%d %H:%M").to_string()),
                );
                self.save_current_state_write("quicksave", &next_idx, &mut meta, false);
            }
            _ => {}
        }
    }

    fn variant_meta_copy(&self, state_id: &str, variant_id: &str) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(st) = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .and_then(Value::as_object)
        {
            for (k, v) in st {
                out.insert(k.clone(), v.clone());
            }
            if let Some(v_obj) = st
                .get("variants")
                .and_then(Value::as_array)
                .and_then(|a| a.get(variant_id.parse::<usize>().unwrap_or(0)))
                .and_then(Value::as_object)
            {
                for (k, v) in v_obj {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        Self::unset_metadata_for_writing(&mut out, true);
        out
    }

    fn save_current_state_write(
        &mut self,
        state_id: &str,
        variant_id: &str,
        metadata: &mut Map<String, Value>,
        set_active: bool,
    ) {
        metadata.insert("lastUpdate".to_string(), Value::from(Self::current_ms()));
        let mut new_state = self.state.clone();
        let ver = new_state
            .get("_meta")
            .and_then(|m| m.get("version"))
            .cloned()
            .unwrap_or_else(|| Value::from(crate::updater::VERSION));
        let gs = new_state
            .get("_meta")
            .and_then(|m| m.get("gameSettings"))
            .cloned();
        let mut m = Map::new();
        m.insert("version".to_string(), ver);
        m.insert("info".to_string(), Value::Object(metadata.clone()));
        if let Some(g) = gs {
            m.insert("gameSettings".to_string(), g);
        }
        new_state.insert("_meta".to_string(), Value::Object(m));

        let states = self.ensure_meta_map("states");
        if !states.contains_key(state_id) {
            let mut sm = metadata.clone();
            sm.insert("variants".to_string(), Value::Array(Vec::new()));
            sm.shift_remove("players");
            sm.shift_remove("language");
            sm.shift_remove("variant");
            states.insert(state_id.to_string(), Value::Object(sm));
        }

        let v_idx: usize = variant_id.parse().unwrap_or(0);
        let v_entry = json!({
            "players": metadata.get("players").cloned().unwrap_or(Value::Null),
            "language": metadata.get("language").cloned().unwrap_or(Value::Null),
            "variant": metadata.get("variant").cloned().unwrap_or(Value::Null),
        });
        if let Some(vars) = states
            .get_mut(state_id)
            .and_then(Value::as_object_mut)
            .and_then(|o| o.get_mut("variants"))
            .and_then(Value::as_array_mut)
        {
            if vars.len() <= v_idx {
                vars.resize(v_idx + 1, Value::Null);
            }
            vars[v_idx] = v_entry;
        }

        self.write_state_to_fs(state_id, variant_id, &new_state);
        if state_id.starts_with("PL:") {
            self.sync_pl_assets(state_id);
            // Synchronously invalidates public_library + assets cache so send_meta_update below carries the new plHash.
            self.notify_public_library_updated(None, None);
        }
        if set_active {
            self.meta_mut().insert(
                "activeState".to_string(),
                json!({ "stateID": state_id, "variantID": variant_id }),
            );
        }
        self.send_meta_update();
    }

    fn sync_pl_assets(&self, state_id: &str) {
        if !self
            .app
            .config
            .get_bool_strict_js("allowPublicLibraryEdits")
        {
            return;
        }
        let first = self.variant_filename(state_id, "0");
        let Some(game_dir) = first.parent() else {
            return;
        };
        let assets_dir = game_dir.join("assets");
        let _ = fs::create_dir_all(&assets_dir);
        let count = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .and_then(|st| st.get("variants"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let mut used = std::collections::HashSet::new();
        for i in 0..count {
            if let Ok(raw) = fs::read_to_string(self.variant_filename(state_id, &i.to_string())) {
                for m in ASSET_REF_RE.find_iter(&raw) {
                    if let Some(name) = m.as_str().split('/').nth(2) {
                        used.insert(name.to_string());
                    }
                }
            }
        }
        for asset in used {
            if let Some(src) = self.app.config.resolve_asset(&asset) {
                let dst = assets_dir.join(&asset);
                if !dst.exists() {
                    let _ = copy_file_atomic(&src, &dst);
                }
            }
        }
    }

    pub async fn receive_state(
        &mut self,
        zip_body: Vec<u8>,
        return_server: &str,
        return_state: &str,
    ) -> Result<(), AppError> {
        self.meta_mut().shift_remove("redirectTo");
        if return_server != "RETURN" {
            self.meta_mut().insert(
                "returnServer".to_string(),
                Value::String(return_server.to_string()),
            );
            self.meta_mut().insert(
                "returnState".to_string(),
                Value::Bool(return_state == "true"),
            );
        }
        if !zip_body.is_empty() {
            self.add_state("serverMove", "file", zip_body, "source", None)
                .await?;
            self.load_state_local(None, "serverMove", "0", None, false);
            self.remove_state("serverMove");
        }
        Ok(())
    }

    pub async fn unlink_state(&mut self, state_id: &str) -> Result<(), AppError> {
        let links: Vec<(usize, String)> = self
            .meta()
            .and_then(|m| m.get("states"))
            .and_then(|s| s.get(state_id))
            .and_then(|st| st.get("variants"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        v.get("link")
                            .and_then(Value::as_str)
                            .map(|l| (i, l.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (idx, link) in links {
            let variant_state =
                importers::read_variant_from_link(&link, &self.app.config, &self.app.http_client)
                    .await?;
            self.write_state_to_fs(state_id, &idx.to_string(), &variant_state);
            if let Some(v_obj) = self
                .ensure_meta_map("states")
                .get_mut(state_id)
                .and_then(|s| s.get_mut("variants"))
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(idx))
                .and_then(Value::as_object_mut)
            {
                v_obj.shift_remove("link");
            }
        }
        if let Some(st_obj) = self
            .ensure_meta_map("states")
            .get_mut(state_id)
            .and_then(Value::as_object_mut)
        {
            st_obj.shift_remove("link");
        }
        self.send_meta_update();
        Ok(())
    }

    pub async fn set_redirect(&mut self, session_id: u64, target: &str) {
        let is_return = target == "return";
        let target_server = if is_return {
            self.meta()
                .and_then(|m| m.get("returnServer"))
                .and_then(Value::as_str)
                .map(|url| json!({ "url": url, "return": false }))
        } else {
            self.app
                .config
                .get("betaServers")
                .get(target)
                .cloned()
                .or_else(|| self.app.config.get("legacyServers").get(target).cloned())
        };

        let Some(server_val) = target_server else {
            return;
        };
        let Some(target_url) = server_val
            .get("url")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            return;
        };
        let should_return = server_val
            .get("return")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let result: Result<(), AppError> = async {
            let state_json = serde_json::to_string(&Value::Object(self.state.clone()))?;
            let assets: Vec<String> = Self::get_asset_list_in_json(&state_json)
                .into_iter()
                .map(|a| a.strip_prefix("/assets/").unwrap_or(&a).to_string())
                .collect();

            let asset_status: Value = self
                .app
                .http_client
                .post(format!("{target_url}/assetcheck"))
                .json(&assets)
                .send()
                .await
                .map_err(|e| AppError::Internal(e.into()))?
                .json()
                .await
                .map_err(|e| AppError::Internal(e.into()))?;

            let return_state_flag = self
                .meta()
                .and_then(|m| m.get("returnState"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let zip_bytes = if !is_return || return_state_flag {
                let mut files = vec![(format!("{}.json", self.id), state_json.into_bytes())];
                if let Some(map) = asset_status.as_object() {
                    for (asset, present) in map {
                        if !present.as_bool().unwrap_or(false) {
                            if let Some(path) = self.app.config.resolve_asset(asset) {
                                if let Ok(data) = fs::read(path) {
                                    files.push((format!("assets/{asset}"), data));
                                }
                            }
                        }
                    }
                }
                tokio::task::spawn_blocking(move || zip_util::create_zip(files, false))
                    .await
                    .map_err(|e| AppError::Internal(e.into()))??
            } else {
                Vec::new()
            };

            let ret_srv = if is_return {
                "RETURN".to_string()
            } else {
                urlencoding::encode(&self.app.config.get_str("externalURL")).to_string()
            };
            let put_url = format!(
                "{target_url}/moveServer/{}/{ret_srv}/{}",
                self.id,
                if should_return { "true" } else { "false" }
            );
            let put_text = self
                .app
                .http_client
                .put(put_url)
                .header("Content-Type", "application/octet-stream")
                .body(zip_bytes)
                .send()
                .await
                .map_err(|e| AppError::Internal(e.into()))?
                .text()
                .await
                .map_err(|e| AppError::Internal(e.into()))?;
            if put_text != "OK" {
                return Err(AppError::Internal(anyhow::anyhow!(
                    "moveServer failed: {put_text}"
                )));
            }

            self.meta_mut()
                .insert("redirectTo".to_string(), server_val.clone());
            self.broadcast(
                "redirect",
                Value::String(format!("{target_url}/{}", self.id)),
                None,
            );
            Ok(())
        }
        .await;

        if let Err(err) = result {
            logging::log(&format!("ERROR - GENERIC setRedirect - {err}"));
            if let Some(p) = self.player_mut(session_id) {
                p.send(
                    "error",
                    Value::String(
                        "There was a problem setting up the redirection. The other server might be offline."
                            .to_string(),
                    ),
                );
            }
        }
    }
}
