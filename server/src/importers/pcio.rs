use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::error::AppError;
use crate::importers::{store_asset_if_missing, MAX_ASSET_BYTES, MAX_JSON_BYTES};
use crate::logging;
use crate::updater;
use crate::zip_util;

static FRENCH_CARD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://playingcards\.io/img/cards(?:-french)?/(hearts|spades|diamonds|clubs)-([2-9jqka]|10)\.svg")
        .expect("valid french card regex")
});
static SPANISH_CARD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"https://playingcards\.io/img/cards-spanish/(coins|cups|swords|clubs)-([0-9]+)\.svg",
    )
    .expect("valid spanish card regex")
});
static GERMAN_CARD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"https://playingcards\.io/img/cards-german/(acorns|bells|hearts|leaves)-([0-9]+)\.svg",
    )
    .expect("valid german card regex")
});
static USERASSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/?userassets").expect("valid userasset regex"));
static KNOWN_SCHEMA_VERSION: i64 = 8;

fn piece_color(name: &str) -> &'static str {
    match name {
        "black" => "#4a4a4a",
        "blue" => "#4c5fea",
        "purple" => "#bc5bee",
        "red" => "#e84242",
        "yellow" => "#e0cb0b",
        "green" => "#23ca5b",
        "orange" => "#e2a633",
        "white" => "#ffffff",
        _ => "#000000",
    }
}

fn map_name(raw: &str, name_map: &HashMap<String, String>) -> String {
    let mut name = if raw.starts_with("/img/") {
        format!("https://playingcards.io{raw}")
    } else {
        raw.to_string()
    };

    if name.starts_with("https://playingcards.io/img/") {
        if name.contains("/cardback") && name.ends_with("blue.svg") {
            name = "/i/cards-default/1B.svg".to_string();
        } else if name.contains("/cardback") && name.ends_with("red.svg") {
            name = "/i/cards-default/2B.svg".to_string();
        } else if name.ends_with("/joker-black.svg") {
            name = "/i/cards-default/2J.svg".to_string();
        } else if name.ends_with("/joker-red.svg") || name.ends_with("/joker-blue.svg") {
            name = "/i/cards-default/1J.svg".to_string();
        } else if let Some(caps) = FRENCH_CARD_RE.captures(&name) {
            let suit = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let rank = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let face = rank.to_ascii_uppercase().replace("10", "T");
            let suit_ch = suit.chars().next().unwrap_or('S').to_ascii_uppercase();
            name = format!("/i/cards-default/{face}{suit_ch}.svg");
        } else if let Some(caps) = SPANISH_CARD_RE.captures(&name) {
            let suit = match caps.get(1).map(|m| m.as_str()).unwrap_or("") {
                "coins" => "Coin",
                "cups" => "Cup",
                "swords" => "Sword",
                "clubs" => "Club",
                _ => "",
            };
            let num = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            name = format!("/i/cards-spanish/{num}{suit}.svg");
        } else if let Some(caps) = GERMAN_CARD_RE.captures(&name) {
            let suit = match caps.get(1).map(|m| m.as_str()).unwrap_or("") {
                "acorns" => "Acorn",
                "bells" => "Bell",
                "hearts" => "Heart",
                "leaves" => "Leaf",
                _ => "",
            };
            let num = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            name = format!("/i/cards-german/{num}{suit}.svg");
        }
    }

    name_map.get(&name).cloned().unwrap_or(name)
}

/// Convert a `.pcio` archive buffer into a VTT state object.
/// Mirrors `server/pcioimport.mjs` core widget types, asset extraction, and automation translation.
pub fn convert_pcio(content: &[u8], config: &Config) -> Result<Value, AppError> {
    let entries = zip_util::list_entries(content)
        .map_err(|e| AppError::user(404, format!("Invalid PCIO ZIP: {e}")))?;
    let widgets_raw = zip_util::read_string(content, "widgets.json", MAX_JSON_BYTES)
        .map_err(|e| AppError::user(404, e.to_string()))?;
    let widgets: Vec<Map<String, Value>> = serde_json::from_str::<Vec<Value>>(&widgets_raw)?
        .into_iter()
        .filter_map(|v| v.as_object().cloned())
        .collect();

    let schema_version: i64 = if entries.contains_key("schemaVersion") {
        zip_util::read_string(content, "schemaVersion", 64)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let mut warnings: Vec<String> = Vec::new();
    let mut name_map: HashMap<String, String> = HashMap::new();

    if let Ok(asset_map_raw) = zip_util::read_string(content, "asset-map.json", MAX_JSON_BYTES) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&asset_map_raw) {
            for (k, v) in map {
                if let Some(vs) = v.as_str() {
                    name_map.insert(format!("package://{vs}"), format!("/assets/{k}"));
                }
            }
        }
    }

    for (filename, size) in &entries {
        if USERASSET_RE.is_match(filename) && !filename.ends_with('/') {
            if *size >= MAX_ASSET_BYTES {
                warnings.push(format!(
                    "Asset {filename} is bigger than 10 MiB and was not imported."
                ));
                continue;
            }
            let asset_bytes = zip_util::read_entry(content, filename, MAX_ASSET_BYTES)
                .map_err(|e| AppError::user(403, e.to_string()))?;
            let stored = store_asset_if_missing(config, &asset_bytes)?;
            name_map.insert(format!("package://{filename}"), format!("/assets/{stored}"));
        }
    }

    let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for widget in &widgets {
        if let Some(id) = widget.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), widget.clone());
        }
    }

    let mut output = Map::new();
    let mut info = Map::new();
    info.insert(
        "importerTemp".to_string(),
        Value::String("PCIO".to_string()),
    );
    info.insert(
        "importerSchemaVersion".to_string(),
        Value::from(schema_version),
    );
    output.insert(
        "_meta".to_string(),
        json!({ "version": updater::VERSION, "info": info }),
    );

    if schema_version > KNOWN_SCHEMA_VERSION {
        warnings.push(format!(
            "This file uses PlayingCards.io format {schema_version} while the importer only knows up to {KNOWN_SCHEMA_VERSION} - anything newer than that is missing."
        ));
    }

    for widget in &widgets {
        let Some(id) = widget.get("id").and_then(Value::as_str) else {
            continue;
        };
        let w_type = widget.get("type").and_then(Value::as_str).unwrap_or("");
        let mut w = Map::new();
        w.insert("id".to_string(), Value::String(id.to_string()));

        let mut x = widget.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let mut y = widget.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        if let Some(parent_id) = widget.get("parent").and_then(Value::as_str) {
            if let Some(p) = by_id.get(parent_id) {
                x -= p.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                y -= p.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            }
        }
        if x != 0.0 {
            w.insert("x".to_string(), Value::from(x));
        }
        if y != 0.0 {
            w.insert("y".to_string(), Value::from(y));
        }
        if let Some(z) = widget.get("z") {
            w.insert("z".to_string(), z.clone());
        }
        if let Some(rot) = widget.get("rotation").and_then(Value::as_f64) {
            if rot != 0.0 {
                w.insert("rotation".to_string(), Value::from(rot));
            }
        }

        let copy_dims = |w: &mut Map<String, Value>, default_w: f64, default_h: f64| {
            let width = widget
                .get("width")
                .and_then(Value::as_f64)
                .unwrap_or(default_w);
            let height = widget
                .get("height")
                .and_then(Value::as_f64)
                .unwrap_or(default_h);
            w.insert("width".to_string(), Value::from(width));
            w.insert("height".to_string(), Value::from(height));
        };

        match w_type {
            "gamePiece" => {
                let pt = widget
                    .get("pieceType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let col = widget
                    .get("color")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                match pt {
                    "checkers" => {
                        w.insert("width".to_string(), Value::from(73.5));
                        w.insert("height".to_string(), Value::from(73.5));
                        w.insert("x".to_string(), Value::from(x + 8.25));
                        w.insert("y".to_string(), Value::from(y + 8.25));
                        w.insert(
                            "faces".to_string(),
                            json!([
                                { "classes": "checkersPiece" },
                                { "classes": "checkersPiece crowned" }
                            ]),
                        );
                        w.insert(
                            "color".to_string(),
                            Value::String(piece_color(col).to_string()),
                        );
                        if widget
                            .get("kinged")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            w.insert("activeFace".to_string(), Value::from(1));
                        }
                    }
                    "classic" => {
                        w.insert("width".to_string(), Value::from(56));
                        w.insert("height".to_string(), Value::from(84));
                        w.insert("x".to_string(), Value::from(x + 17.0));
                        w.insert("y".to_string(), Value::from(y + 3.0));
                        w.insert(
                            "classes".to_string(),
                            Value::String("classicPiece".to_string()),
                        );
                        w.insert(
                            "color".to_string(),
                            Value::String(piece_color(col).to_string()),
                        );
                    }
                    "pin" => {
                        w.insert("width".to_string(), Value::from(35.85));
                        w.insert("height".to_string(), Value::from(43.83));
                        w.insert("classes".to_string(), Value::String("pinPiece".to_string()));
                        w.insert(
                            "color".to_string(),
                            Value::String(piece_color(col).to_string()),
                        );
                    }
                    _ => {
                        w.insert(
                            "image".to_string(),
                            Value::String(format!(
                                "https://playingcards.io/img/pieces/{col}-{pt}.svg"
                            )),
                        );
                        copy_dims(&mut w, 90.0, 90.0);
                    }
                }
            }
            "hand" => {
                if widget.get("enabled").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                w.insert("type".to_string(), Value::String("holder".to_string()));
                w.insert("onEnter".to_string(), json!({ "activeFace": 1 }));
                w.insert("onLeave".to_string(), json!({ "activeFace": 0 }));
                w.insert("inheritChildZ".to_string(), Value::Bool(true));
                w.insert("childrenPerOwner".to_string(), Value::Bool(true));
                w.insert("dropShadow".to_string(), Value::Bool(true));
                w.insert("hidePlayerCursors".to_string(), Value::Bool(true));
                let default_text = if id == "hand" { "Your hand" } else { "Private" };
                let text = widget
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_text);
                w.insert("text".to_string(), Value::String(text.to_string()));
                copy_dims(&mut w, 1500.0, 180.0);
            }
            "cardPile" => {
                w.insert("type".to_string(), Value::String("holder".to_string()));
                copy_dims(&mut w, 111.0, 168.0);
                if let Some(allowed) = widget.get("allowedDecks").and_then(Value::as_array) {
                    let dt: Vec<Value> = allowed
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|d| json!({ "deck": d }))
                        .collect();
                    w.insert("dropTarget".to_string(), Value::Array(dt));
                }
                if widget.get("layoutType").and_then(Value::as_str) == Some("freeform") {
                    w.insert("alignChildren".to_string(), Value::Bool(false));
                }
            }
            "cardDeck" => {
                w.insert("type".to_string(), Value::String("deck".to_string()));
                if let Some(p) = widget.get("parent") {
                    w.insert("parent".to_string(), p.clone());
                }
                if let Some(ct) = widget.get("cardTypes") {
                    w.insert("cardTypes".to_string(), ct.clone());
                }
                let mut defaults = Map::new();
                let cw = widget
                    .get("cardWidth")
                    .and_then(Value::as_f64)
                    .unwrap_or(103.0);
                let ch = widget
                    .get("cardHeight")
                    .and_then(Value::as_f64)
                    .unwrap_or(160.0);
                if cw != 103.0 {
                    defaults.insert("width".to_string(), Value::from(cw));
                }
                if ch != 160.0 {
                    defaults.insert("height".to_string(), Value::from(ch));
                }
                w.insert("cardDefaults".to_string(), Value::Object(defaults));

                let mut templates = Vec::new();
                for key in ["backTemplate", "faceTemplate"] {
                    if let Some(mut tpl) = widget.get(key).and_then(Value::as_object).cloned() {
                        if let Some(objs) = tpl.get_mut("objects").and_then(Value::as_array_mut) {
                            for obj in objs.iter_mut() {
                                if let Some(o) = obj.as_object_mut() {
                                    if let Some(val) = o.get("value").and_then(Value::as_str) {
                                        o.insert(
                                            "value".to_string(),
                                            Value::String(map_name(val, &name_map)),
                                        );
                                    }
                                    if let Some(wv) = o.shift_remove("w") {
                                        o.insert("width".to_string(), wv);
                                    }
                                    if let Some(hv) = o.shift_remove("h") {
                                        o.insert("height".to_string(), hv);
                                    }
                                }
                            }
                            objs.insert(
                                0,
                                json!({
                                    "width": cw,
                                    "height": ch,
                                    "type": "image",
                                    "dynamicProperties": {
                                        "value": if key == "backTemplate" { "back" } else { "face" }
                                    }
                                }),
                            );
                        }
                        templates.push(Value::Object(tpl));
                    }
                }
                w.insert("faceTemplates".to_string(), Value::Array(templates));
            }
            "card" | "piece" | "chooser" => {
                let Some(deck_id) = widget.get("deck").and_then(Value::as_str) else {
                    continue;
                };
                if !by_id.contains_key(deck_id) {
                    continue;
                }
                w.insert("type".to_string(), Value::String("card".to_string()));
                w.insert("deck".to_string(), Value::String(deck_id.to_string()));
                let card_type = if w_type == "chooser" {
                    "chooser"
                } else {
                    widget.get("cardType").and_then(Value::as_str).unwrap_or("")
                };
                w.insert("cardType".to_string(), Value::String(card_type.to_string()));
                if let Some(p) = widget.get("parent") {
                    w.insert("parent".to_string(), p.clone());
                }
                if widget
                    .get("faceup")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    w.insert("activeFace".to_string(), Value::from(1));
                }
                if let Some(owner) = widget.get("owner") {
                    w.insert("owner".to_string(), owner.clone());
                }
            }
            "counter" => {
                w.insert("type".to_string(), Value::String("label".to_string()));
                w.insert("y".to_string(), Value::from(y + 5.0));
                copy_dims(&mut w, 140.0, 44.0);
                let val = widget
                    .get("counterValue")
                    .cloned()
                    .unwrap_or_else(|| Value::from(0));
                w.insert("text".to_string(), val);
                if widget.get("allowPlayerEditValue").and_then(Value::as_bool) != Some(false) {
                    w.insert("editable".to_string(), Value::Bool(true));
                }
            }
            "labelText" => {
                w.insert("type".to_string(), Value::String("label".to_string()));
                if let Some(t) = widget.get("labelContent") {
                    w.insert("text".to_string(), t.clone());
                }
                copy_dims(&mut w, 100.0, 60.0);
            }
            "board" => {
                if let Some(img) = widget.get("boardImage").and_then(Value::as_str) {
                    w.insert("image".to_string(), Value::String(map_name(img, &name_map)));
                }
                w.insert("movable".to_string(), Value::Bool(false));
                w.insert("layer".to_string(), Value::from(-4));
                copy_dims(&mut w, 1000.0, 600.0);
            }
            "spinner" => {
                w.insert("type".to_string(), Value::String("spinner".to_string()));
                if let Some(opts) = widget.get("options") {
                    w.insert("options".to_string(), opts.clone());
                }
                copy_dims(&mut w, 110.0, 110.0);
            }
            "timer" => {
                w.insert("type".to_string(), Value::String("timer".to_string()));
                w.insert("clickable".to_string(), Value::Bool(false));
                let count_up = widget
                    .get("timerCountUp")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                w.insert("countdown".to_string(), Value::Bool(!count_up));
                let length = widget
                    .get("timerLength")
                    .cloned()
                    .unwrap_or_else(|| Value::from(0));
                if count_up {
                    w.insert("start".to_string(), Value::from(0));
                    w.insert("end".to_string(), length.clone());
                } else {
                    w.insert("start".to_string(), length.clone());
                    w.insert("end".to_string(), Value::from(0));
                }
                w.insert(
                    "milliseconds".to_string(),
                    widget.get("pauseTime").cloned().unwrap_or(length),
                );
            }
            "seat" => {
                w.insert("type".to_string(), Value::String("seat".to_string()));
                w.insert(
                    "display".to_string(),
                    Value::String("seatIndex".to_string()),
                );
                w.insert(
                    "displayEmpty".to_string(),
                    Value::String("seatIndex".to_string()),
                );
                w.insert("hideWhenUnused".to_string(), Value::Bool(true));
                if let Some(idx) = widget.get("seatIndex").and_then(Value::as_i64) {
                    w.insert("index".to_string(), Value::from(idx + 1));
                }
                w.insert("width".to_string(), Value::from(42));
                w.insert("height".to_string(), Value::from(42));
            }
            "automationButton" | "turnButton" => {
                w.insert("type".to_string(), Value::String("button".to_string()));
                if let Some(label) = widget
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    w.insert("text".to_string(), Value::String(label.to_string()));
                }
                if w_type == "turnButton" {
                    w.insert("width".to_string(), Value::from(162));
                    w.insert("height".to_string(), Value::from(66));
                    w.insert("clickRoutine".to_string(), json!([{ "func": "TURN" }]));
                } else {
                    copy_dims(&mut w, 80.0, 80.0);
                    w.insert("clickRoutine".to_string(), Value::Array(Vec::new()));
                }
            }
            "dice" => {
                w.insert("type".to_string(), Value::String("dice".to_string()));
                copy_dims(&mut w, 50.0, 50.0);
            }
            "separator" => {
                w.insert("movable".to_string(), Value::Bool(false));
                w.insert("layer".to_string(), Value::from(-1));
                let thickness = widget
                    .get("mainThickness")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                if widget.get("separatorType").and_then(Value::as_str) == Some("horizontal") {
                    w.insert(
                        "width".to_string(),
                        Value::from(widget.get("width").and_then(Value::as_f64).unwrap_or(150.0)),
                    );
                    w.insert("height".to_string(), Value::from(thickness));
                } else {
                    w.insert("width".to_string(), Value::from(thickness));
                    w.insert(
                        "height".to_string(),
                        Value::from(
                            widget
                                .get("height")
                                .and_then(Value::as_f64)
                                .unwrap_or(150.0),
                        ),
                    );
                }
            }
            other => {
                w.insert("type".to_string(), Value::String("label".to_string()));
                w.insert(
                    "width".to_string(),
                    Value::from(widget.get("width").and_then(Value::as_f64).unwrap_or(100.0)),
                );
                w.insert(
                    "height".to_string(),
                    Value::from(
                        widget
                            .get("height")
                            .and_then(Value::as_f64)
                            .unwrap_or(100.0),
                    ),
                );
                w.insert(
                    "text".to_string(),
                    Value::String(format!("{other} not imported")),
                );
                w.insert("css".to_string(), Value::String("background: repeating-linear-gradient(45deg, red, red 10px, darkred 10px, darkred 20px); color: white; text-shadow: 0 0 4px black;".to_string()));
                warnings.push(format!("Widget type \"{other}\" cannot be imported."));
            }
        }

        if let Some(img) = w.get("image").and_then(Value::as_str).map(String::from) {
            w.insert(
                "image".to_string(),
                Value::String(map_name(&img, &name_map)),
            );
        }

        output.insert(id.to_string(), Value::Object(w));
    }

    if !warnings.is_empty() {
        logging::log(&format!(
            "PCIO import (schema version {schema_version}): {} warnings: {}",
            warnings.len(),
            warnings.join(" ")
        ));
        if let Some(meta_info) = output
            .get_mut("_meta")
            .and_then(|m| m.get_mut("info"))
            .and_then(Value::as_object_mut)
        {
            meta_info.insert(
                "importerWarnings".to_string(),
                Value::Array(warnings.into_iter().map(Value::String).collect()),
            );
        }
    }

    Ok(Value::Object(output))
}
