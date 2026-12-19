use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::error::AppError;
use crate::importers::store_asset_if_missing;
use crate::logging;
use crate::updater;
use crate::zip_util;

static TTS_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\?id=([0-9]+)").expect("valid TTS id regex"));
static UGC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/ugc/[0-9]+/[0-9A-F]+/").expect("valid UGC regex"));
static INVISIBLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Trigger$|^(Fog|Custom_PDF|Custom_Audio|Tileset_)").expect("valid invisible regex")
});
static PIECE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Backgammon|Block|Checker|Chess|Chinese_Checkers_Piece|Chip|Coin|Domino|Figurine|Mahjong|Pawn|PlayerPawn|go_game_piece|reversi)")
        .expect("valid piece regex")
});
static ROUND_PIECE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Backgammon|Checker|Chip|Coin|PlayerPawn|go_game_piece|reversi)")
        .expect("valid round piece regex")
});
static BBCODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\[/?(b|i|u|h[1-3]|strike|spoiler|noparse|quote|code|list|olist|table|tr|td|th|img|url|previewyoutube|hr|carousel|nolinebreak|sub|sup|size|color|center)(=[^\]]*)?\]")
        .expect("valid bbcode regex")
});
static MULTI_NL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid multi-nl regex"));

const PIXELS_PER_UNIT: f64 = 50.0;
const MAX_WARNINGS: usize = 100;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn player_color(name: &str) -> &'static str {
    match name {
        "White" => "#ffffff",
        "Brown" => "#703a16",
        "Red" => "#da1917",
        "Orange" => "#f3631c",
        "Yellow" => "#e6e42d",
        "Green" => "#31b32b",
        "Teal" => "#21b198",
        "Blue" => "#118ed7",
        "Purple" => "#9741da",
        "Pink" => "#f570ce",
        "Grey" => "#808080",
        "Black" => "#404040",
        _ => "#999999",
    }
}

fn dice_sides(name: &str) -> Option<usize> {
    match name {
        "Die_4" => Some(4),
        "Die_6" | "Die_6_Rounded" | "Die_Piecepack" => Some(6),
        "Die_8" => Some(8),
        "Die_10" => Some(10),
        "Die_12" => Some(12),
        "Die_20" => Some(20),
        _ => None,
    }
}

/// Extract the Steam Workshop item ID if `link` is a TTS Workshop URL.
pub fn is_tts_link(link: &str) -> Option<String> {
    TTS_ID_RE
        .captures(link)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

async fn published_file_details(id: &str, http: &reqwest::Client) -> Result<Value, AppError> {
    let body = format!("itemcount=1&publishedfileids[0]={id}");
    let val: Value = http
        .post("http://api.steampowered.com/ISteamRemoteStorage/GetPublishedFileDetails/v1")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| AppError::user(404, format!("Steam API request failed: {e}")))?
        .json()
        .await
        .map_err(|e| AppError::user(404, format!("Invalid Steam API response: {e}")))?;

    val.get("response")
        .and_then(|r| r.get("publishedfiledetails"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .ok_or_else(|| AppError::user(404, "Missing workshop file details."))
}

pub async fn resolve_link(link: &str, http: &reqwest::Client) -> Result<String, AppError> {
    let Some(id) = is_tts_link(link) else {
        return Ok(link.to_string());
    };
    logging::log(&format!("resolving TTS link with ID {id}"));
    let details = published_file_details(&id, http).await?;
    details
        .get("file_url")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| AppError::user(404, "Workshop item has no downloadable file_url."))
}

struct ImportCtx {
    used_ids: HashSet<String>,
    next_id: u64,
    img_sizes: HashMap<String, (u32, u32)>,
    failed_images: HashSet<String>,
    warnings: Vec<String>,
    warned: HashSet<String>,
    suppressed: usize,
}

impl ImportCtx {
    fn new() -> Self {
        Self {
            used_ids: HashSet::new(),
            next_id: 1,
            img_sizes: HashMap::new(),
            failed_images: HashSet::new(),
            warnings: Vec::new(),
            warned: HashSet::new(),
            suppressed: 0,
        }
    }

    fn warn(&mut self, text: impl Into<String>) {
        let s = text.into();
        if !self.warned.insert(s.clone()) {
            return;
        }
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(s);
        } else {
            self.suppressed += 1;
        }
    }

    fn get_id(&mut self, obj: &Map<String, Value>) -> String {
        let mut id = obj
            .get("GUID")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                let n = self.next_id;
                self.next_id += 1;
                n.to_string()
            });
        while self.used_ids.contains(&id) {
            id = format!("{id}-{}", self.next_id);
            self.next_id += 1;
        }
        self.used_ids.insert(id.clone());
        id
    }

    fn img_size(&self, url: &str) -> (u32, u32) {
        self.img_sizes.get(url).copied().unwrap_or((1, 1))
    }
}

fn process_url(url: &str) -> String {
    if let Some(m) = UGC_RE.find(url) {
        format!("https://steamusercontent-a.akamaihd.net{}", m.as_str())
    } else if let Some(rest) = url.strip_prefix("http:") {
        format!("https:{rest}")
    } else {
        url.to_string()
    }
}

fn extract_num(v: Option<&Value>, fallback: f64) -> f64 {
    let Some(val) = v else {
        return fallback;
    };
    let candidate = match val {
        Value::Object(m) => m.values().next().unwrap_or(val),
        _ => val,
    };
    match candidate {
        Value::Number(n) => n.as_f64().unwrap_or(fallback),
        Value::String(s) => s.parse::<f64>().unwrap_or(fallback),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => fallback,
    }
}

fn to_color(v: Option<&Value>, fallback: &str) -> String {
    let Some(obj) = v.and_then(Value::as_object) else {
        return fallback.to_string();
    };
    let chan = |k: &str| -> u8 {
        (extract_num(obj.get(k), 0.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    format!("#{:02x}{:02x}{:02x}", chan("r"), chan("g"), chan("b"))
}

fn is_face_down(o: &Map<String, Value>) -> bool {
    let rot_z = o
        .get("Transform")
        .and_then(|t| extract_num(t.get("rotZ"), 0.0).into());
    let rz = (rot_z.unwrap_or(0.0) % 360.0 + 360.0) % 360.0;
    rz > 90.0 && rz < 270.0
}

fn place(o: &Map<String, Value>, widget: &mut Map<String, Value>) {
    let t = o.get("Transform");
    let pos_x = t.map(|t| extract_num(t.get("posX"), 0.0)).unwrap_or(0.0);
    let pos_y = t.map(|t| extract_num(t.get("posY"), 0.0)).unwrap_or(0.0);
    let pos_z = t.map(|t| extract_num(t.get("posZ"), 0.0)).unwrap_or(0.0);
    let rot_y = t.map(|t| extract_num(t.get("rotY"), 0.0)).unwrap_or(0.0);

    let mut rotation = (rot_y % 180.0 + 180.0) % 180.0;
    if rotation > 90.0 {
        rotation -= 180.0;
    }
    if rotation.round() != 0.0 {
        widget.insert("rotation".to_string(), Value::from(rotation.round() as i64));
    }

    if widget.get("parent").is_some_and(|v| !v.is_null()) {
        return;
    }
    let w = widget.get("width").and_then(Value::as_f64).unwrap_or(0.0);
    let h = widget.get("height").and_then(Value::as_f64).unwrap_or(0.0);
    widget.insert(
        "x".to_string(),
        Value::from((800.0 + pos_x * PIXELS_PER_UNIT - w / 2.0).round() as i64),
    );
    widget.insert(
        "y".to_string(),
        Value::from((500.0 - pos_z * PIXELS_PER_UNIT - h / 2.0).round() as i64),
    );
    if pos_y > 0.0 {
        widget.insert("z".to_string(), Value::from((pos_y * 10.0).round() as i64));
    }
}

fn parse_image_dimensions(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() >= 24 && &buf[1..4] == b"PNG" {
        let w = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let h = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
        return Some((w, h));
    }
    let mut offset = 4usize;
    while offset + 9 < buf.len() {
        let seg_len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
        offset += seg_len;
        if offset + 8 < buf.len() && matches!(buf[offset + 1], 0xC0..=0xC2) {
            let h = u16::from_be_bytes([buf[offset + 5], buf[offset + 6]]) as u32;
            let w = u16::from_be_bytes([buf[offset + 7], buf[offset + 8]]) as u32;
            return Some((w, h));
        }
        offset += 2;
    }
    None
}

fn collect_image_urls(objects: &[Value], out: &mut HashSet<String>) {
    for val in objects {
        let Some(o) = val.as_object() else {
            continue;
        };
        let name = o.get("Name").and_then(Value::as_str).unwrap_or("");
        if INVISIBLE_RE.is_match(name) {
            continue;
        }
        if let Some(cd) = o.get("CustomDeck").and_then(Value::as_object) {
            for deck in cd.values() {
                if let Some(u) = deck.get("FaceURL").and_then(Value::as_str) {
                    if !u.is_empty() {
                        out.insert(process_url(u));
                    }
                }
            }
        }
        if let Some(u) = o
            .get("CustomImage")
            .and_then(|c| c.get("ImageURL"))
            .and_then(Value::as_str)
        {
            if !u.is_empty() {
                out.insert(process_url(u));
            }
        }
        if let Some(contained) = o.get("ContainedObjects").and_then(Value::as_array) {
            collect_image_urls(contained, out);
        }
    }
}

async fn prefetch_image_sizes(objects: &[Value], ctx: &mut ImportCtx, http: &reqwest::Client) {
    let mut urls = HashSet::new();
    collect_image_urls(objects, &mut urls);
    for url in urls {
        if !url.starts_with("http") {
            continue;
        }
        let res = http
            .get(&url)
            .header("Range", "bytes=0-40000")
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        if let Ok(resp) = res {
            if let Ok(bytes) = resp.bytes().await {
                if let Some(dims) = parse_image_dimensions(&bytes) {
                    ctx.img_sizes.insert(url, dims);
                    continue;
                }
            }
        }
        ctx.failed_images.insert(url);
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('$', "&#36;")
}

fn add_deck(
    o: &Map<String, Value>,
    ctx: &mut ImportCtx,
    parent: Option<&str>,
) -> Option<Map<String, Value>> {
    let custom_deck = o.get("CustomDeck").and_then(Value::as_object)?;
    let raw_ids: Vec<i64> = if let Some(arr) = o.get("DeckIDs").and_then(Value::as_array) {
        arr.iter()
            .map(|v| extract_num(Some(v), f64::NAN) as i64)
            .collect()
    } else if let Some(cid) = o.get("CardID") {
        vec![extract_num(Some(cid), f64::NAN) as i64]
    } else {
        Vec::new()
    };

    let card_ids: Vec<i64> = raw_ids
        .into_iter()
        .filter(|id| *id >= 0 && custom_deck.contains_key(&(*id / 100).to_string()))
        .collect();
    if card_ids.is_empty() {
        ctx.warn("A deck without card images was skipped during TTS import.");
        return None;
    }

    let first_deck_key = (card_ids[0] / 100).to_string();
    let first_deck = custom_deck.get(&first_deck_key)?.as_object()?;
    let face_url = process_url(
        first_deck
            .get("FaceURL")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let (dw, dh) = ctx.img_size(&face_url);
    let cols = extract_num(first_deck.get("NumWidth"), 10.0).max(1.0);
    let rows = extract_num(first_deck.get("NumHeight"), 7.0).max(1.0);
    let mut cw = dw as f64 / cols;
    let mut ch = dh as f64 / rows;
    let scale = if cw > ch { 160.0 / cw } else { 160.0 / ch };
    cw *= scale;
    ch *= scale;

    let id = ctx.get_id(o);
    let mut card_types = Map::new();
    let mut widgets = Map::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let face_down = is_face_down(o);
    let mut has_unique_back = false;
    let mut has_simple_back = false;

    for card_id in card_ids {
        let dk = (card_id / 100).to_string();
        let offset = card_id % 100;
        let Some(d_obj) = custom_deck.get(&dk).and_then(Value::as_object) else {
            continue;
        };
        let c_cols = extract_num(d_obj.get("NumWidth"), 10.0).max(1.0);
        let c_rows = extract_num(d_obj.get("NumHeight"), 7.0).max(1.0);
        let back_url = process_url(d_obj.get("BackURL").and_then(Value::as_str).unwrap_or(""));
        let unique_back = d_obj
            .get("UniqueBack")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut ct = Map::new();
        ct.insert(
            "face".to_string(),
            Value::String(process_url(
                d_obj.get("FaceURL").and_then(Value::as_str).unwrap_or(""),
            )),
        );
        if unique_back {
            has_unique_back = true;
            ct.insert("back".to_string(), Value::String(back_url));
        } else {
            has_simple_back = true;
            ct.insert("simpleBack".to_string(), Value::String(back_url));
        }
        ct.insert(
            "offsetX".to_string(),
            Value::from((offset as f64 % c_cols).round() as i64),
        );
        ct.insert(
            "offsetY".to_string(),
            Value::from((offset as f64 / c_cols).floor().round() as i64),
        );
        ct.insert("deckWidth".to_string(), Value::from(c_cols.round() as i64));
        ct.insert("deckHeight".to_string(), Value::from(c_rows.round() as i64));
        card_types.insert(card_id.to_string(), Value::Object(ct));

        let cnt_key = format!("{id}-{card_id}");
        let idx = {
            let e = counts.entry(cnt_key).or_insert(0);
            *e += 1;
            *e
        };
        let wid = format!("{id}-{card_id}-{idx}");
        let mut card = Map::new();
        card.insert("id".to_string(), Value::String(wid.clone()));
        card.insert("type".to_string(), Value::String("card".to_string()));
        card.insert("parent".to_string(), Value::String(format!("{id}-pile")));
        card.insert("deck".to_string(), Value::String(id.clone()));
        card.insert("cardType".to_string(), Value::String(card_id.to_string()));
        if !face_down {
            card.insert("activeFace".to_string(), Value::from(1));
        }
        widgets.insert(wid, Value::Object(card));
    }

    let mut back_objects = Vec::new();
    if has_unique_back {
        back_objects.push(json!({
            "type": "image",
            "css": {
                "background-size": "calc(var(--width) * var(--deckWidth) * 1px) calc(var(--height) * var(--deckHeight) * 1px)",
                "background-position": "calc(var(--width) * var(--offsetX) * -1px) calc(var(--height) * var(--offsetY) * -1px)"
            },
            "dynamicProperties": { "value": "back", "width": "width", "height": "height" }
        }));
    }
    if has_simple_back || back_objects.is_empty() {
        back_objects.push(json!({
            "type": "image",
            "color": "transparent",
            "dynamicProperties": { "value": "simpleBack", "width": "width", "height": "height" }
        }));
    }

    let deck = json!({
        "id": id,
        "parent": parent,
        "type": "deck",
        "cardTypes": card_types,
        "cardDefaults": {
            "width": cw.round() as i64,
            "height": ch.round() as i64,
            "enlarge": 4,
            "css": {
                "--offsetX": "${PROPERTY offsetX}",
                "--offsetY": "${PROPERTY offsetY}",
                "--deckWidth": "${PROPERTY deckWidth}",
                "--deckHeight": "${PROPERTY deckHeight}",
                "--width": "${PROPERTY width}",
                "--height": "${PROPERTY height}"
            }
        },
        "faceTemplates": [
            { "objects": back_objects },
            { "objects": [{
                "type": "image",
                "css": {
                    "background-size": "calc(var(--width) * var(--deckWidth) * 1px) calc(var(--height) * var(--deckHeight) * 1px)",
                    "background-position": "calc(var(--width) * var(--offsetX) * -1px) calc(var(--height) * var(--offsetY) * -1px)"
                },
                "dynamicProperties": { "value": "face", "width": "width", "height": "height" }
            }]}
        ]
    });

    if widgets.len() > 1 {
        let mut pile = Map::new();
        pile.insert("id".to_string(), Value::String(format!("{id}-pile")));
        if let Some(p) = parent {
            pile.insert("parent".to_string(), Value::String(p.to_string()));
        }
        pile.insert("type".to_string(), Value::String("pile".to_string()));
        pile.insert("width".to_string(), Value::from(cw.round() as i64));
        pile.insert("height".to_string(), Value::from(ch.round() as i64));
        place(o, &mut pile);
        widgets.insert(format!("{id}-pile"), Value::Object(pile));
    } else {
        let mut pos = Map::new();
        if let Some(p) = parent {
            pos.insert("parent".to_string(), Value::String(p.to_string()));
        }
        pos.insert("width".to_string(), Value::from(cw.round() as i64));
        pos.insert("height".to_string(), Value::from(ch.round() as i64));
        place(o, &mut pos);
        pos.shift_remove("width");
        pos.shift_remove("height");
        for w in widgets.values_mut() {
            if let Some(w_obj) = w.as_object_mut() {
                for (k, v) in &pos {
                    w_obj.insert(k.clone(), v.clone());
                }
            }
        }
    }

    widgets.insert(id, deck);
    Some(widgets)
}

fn add_object(
    o: &Map<String, Value>,
    ctx: &mut ImportCtx,
    parent: Option<&str>,
) -> Option<Map<String, Value>> {
    let name = o.get("Name").and_then(Value::as_str).unwrap_or("");
    if INVISIBLE_RE.is_match(name) {
        return None;
    }
    if o.get("LuaScript")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || o.get("XmlUI")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        ctx.warn("This mod is scripted (Lua/XML UI) - VirtualTabletop cannot run that script, so everything it automated has to be done by hand.");
    }

    if o.contains_key("CustomDeck") {
        return add_deck(o, ctx, parent);
    }
    if name == "Custom_Dice" || name.starts_with("Die_") {
        let sides = dice_sides(name).unwrap_or(6);
        let faces: Vec<Value> = (1..=sides).map(Value::from).collect();
        let scale_x = o
            .get("Transform")
            .map(|t| extract_num(t.get("scaleX"), 1.0))
            .unwrap_or(1.0);
        let size = (50.0 * scale_x).round().clamp(40.0, 200.0) as i64;
        let id = ctx.get_id(o);
        let mut w = Map::new();
        w.insert("id".to_string(), Value::String(id.clone()));
        if let Some(p) = parent {
            w.insert("parent".to_string(), Value::String(p.to_string()));
        }
        w.insert("type".to_string(), Value::String("dice".to_string()));
        w.insert("width".to_string(), Value::from(size));
        w.insert("height".to_string(), Value::from(size));
        w.insert("movable".to_string(), Value::Bool(true));
        w.insert(
            "color".to_string(),
            Value::String(to_color(o.get("ColorDiffuse"), "#f0f0f0")),
        );
        w.insert("faces".to_string(), Value::Array(faces));
        w.insert("shape3d".to_string(), Value::Bool(true));
        place(o, &mut w);
        let mut out = Map::new();
        out.insert(id, Value::Object(w));
        return Some(out);
    }
    if name == "Notecard" {
        let title = o
            .get("Nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let body = o
            .get("Description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if title.is_empty() && body.is_empty() {
            return None;
        }
        let id = ctx.get_id(o);
        let html = format!(
            "{}{}",
            if !title.is_empty() {
                format!(
                    "<b>{}</b><br>{}",
                    escape_html(title),
                    if !body.is_empty() { "<br>" } else { "" }
                )
            } else {
                String::new()
            },
            escape_html(body).replace('\n', "<br>")
        );
        let mut w = Map::new();
        w.insert("id".to_string(), Value::String(id.clone()));
        if let Some(p) = parent {
            w.insert("parent".to_string(), Value::String(p.to_string()));
        }
        w.insert("width".to_string(), Value::from(240));
        w.insert("height".to_string(), Value::from(120));
        w.insert("movable".to_string(), Value::Bool(true));
        w.insert("html".to_string(), Value::String(html));
        w.insert(
            "css".to_string(),
            Value::String("background: #fdf8d8; color: #333333; border-radius: 4px; font-size: 13px; padding: 6px 8px; box-sizing: border-box; overflow-wrap: break-word; overflow: hidden; white-space: pre-wrap".to_string()),
        );
        place(o, &mut w);
        let mut out = Map::new();
        out.insert(id, Value::Object(w));
        return Some(out);
    }
    if let Some(contained) = o.get("ContainedObjects").and_then(Value::as_array) {
        if !contained.is_empty() {
            return Some(add_recursive(contained, ctx, parent));
        }
    }
    if let Some(ci) = o.get("CustomImage").and_then(Value::as_object) {
        if let Some(raw_img) = ci.get("ImageURL").and_then(Value::as_str) {
            let image = process_url(raw_img);
            let (iw, ih) = ctx.img_size(&image);
            let aspect = if iw > 0 && ih > 0 {
                iw as f64 / ih as f64
            } else {
                1.0
            };
            let base = if name.starts_with("Custom_Board") {
                600.0
            } else if name.starts_with("Custom_Token") {
                100.0
            } else if name.starts_with("Figurine") {
                60.0 * extract_num(ci.get("ImageScalar"), 1.0)
            } else {
                150.0
            };
            let sx = o
                .get("Transform")
                .map(|t| extract_num(t.get("scaleX"), 1.0))
                .unwrap_or(1.0);
            let sz = o
                .get("Transform")
                .map(|t| extract_num(t.get("scaleZ"), 1.0))
                .unwrap_or(1.0);
            let id = ctx.get_id(o);
            let mut w = Map::new();
            w.insert("id".to_string(), Value::String(id.clone()));
            if let Some(p) = parent {
                w.insert("parent".to_string(), Value::String(p.to_string()));
            }
            w.insert(
                "width".to_string(),
                Value::from(
                    (base * sx * if aspect < 1.0 { aspect } else { 1.0 })
                        .round()
                        .clamp(8.0, 1600.0) as i64,
                ),
            );
            w.insert(
                "height".to_string(),
                Value::from(
                    (base * sz / if aspect > 1.0 { aspect } else { 1.0 })
                        .round()
                        .clamp(8.0, 1000.0) as i64,
                ),
            );
            w.insert("image".to_string(), Value::String(image));
            if o.get("Locked").and_then(Value::as_bool).unwrap_or(false) {
                w.insert("movable".to_string(), Value::Bool(false));
                w.insert("layer".to_string(), Value::from(-4));
            }
            place(o, &mut w);
            let mut out = Map::new();
            out.insert(id, Value::Object(w));
            return Some(out);
        }
    }

    let text = o
        .get("Nickname")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() && !PIECE_RE.is_match(name) {
        return None;
    }
    let sx = o
        .get("Transform")
        .map(|t| extract_num(t.get("scaleX"), 1.0))
        .unwrap_or(1.0);
    let size = (50.0 * sx).round().clamp(40.0, 400.0) as i64;
    let color = to_color(o.get("ColorDiffuse"), "#cccccc");
    let id = ctx.get_id(o);
    let mut w = Map::new();
    w.insert("id".to_string(), Value::String(id.clone()));
    if let Some(p) = parent {
        w.insert("parent".to_string(), Value::String(p.to_string()));
    }
    w.insert("width".to_string(), Value::from(size));
    w.insert("height".to_string(), Value::from(size));
    w.insert(
        "borderRadius".to_string(),
        if ROUND_PIECE_RE.is_match(name) {
            Value::String("50%".to_string())
        } else {
            Value::from(8)
        },
    );
    w.insert("text".to_string(), Value::String(text.to_string()));
    w.insert(
        "css".to_string(),
        Value::String(format!(
            "background-color: {color}; border: 1px solid #0006; font-size: 10px; line-height: 1.1; display: flex; align-items: center; justify-content: center; text-align: center; word-break: break-word; overflow: hidden"
        )),
    );
    place(o, &mut w);
    let mut out = Map::new();
    out.insert(id, Value::Object(w));
    Some(out)
}

fn add_recursive(
    objects: &[Value],
    ctx: &mut ImportCtx,
    parent: Option<&str>,
) -> Map<String, Value> {
    let mut widgets = Map::new();
    for val in objects {
        let Some(o) = val.as_object() else {
            continue;
        };
        if let Some(created) = add_object(o, ctx, parent) {
            for (k, mut v) in created {
                if let Some(w_obj) = v.as_object_mut() {
                    if w_obj.get("parent").is_some_and(Value::is_null) {
                        w_obj.shift_remove("parent");
                    }
                }
                widgets.insert(k, v);
            }
        }
    }
    widgets
}

async fn convert_tts(
    save_json: Value,
    workshop: Map<String, Value>,
    http: &reqwest::Client,
) -> Result<Value, AppError> {
    let mut ctx = ImportCtx::new();
    let empty_vec = Vec::new();
    let objects = save_json
        .get("ObjectStates")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    prefetch_image_sizes(objects, &mut ctx, http).await;

    let mut hand_colors: Vec<String> = Vec::new();
    let mut seen_colors = HashSet::new();
    if let Some(ht) = save_json
        .get("Hands")
        .and_then(|h| h.get("HandTransforms"))
        .and_then(Value::as_array)
    {
        for h in ht {
            if let Some(c) = h
                .get("Color")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if seen_colors.insert(c.to_string()) {
                    hand_colors.push(c.to_string());
                }
            }
        }
    }
    for o in objects {
        if o.get("Name").and_then(Value::as_str) == Some("HandTrigger") {
            if let Some(c) = o
                .get("FogColor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if seen_colors.insert(c.to_string()) {
                    hand_colors.push(c.to_string());
                }
            }
        }
    }
    let has_hand = !hand_colors.is_empty()
        || save_json
            .get("Hands")
            .and_then(|h| h.get("Enable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let mut widgets = add_recursive(objects, &mut ctx, None);

    if let Some(table_url) = save_json
        .get("TableURL")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        widgets.insert(
            "back".to_string(),
            json!({
                "id": "back",
                "x": 0, "y": 0, "width": 1600, "height": 1000,
                "layer": -9, "movable": false,
                "image": process_url(table_url),
                "css": "background-size: cover"
            }),
        );
    }

    if has_hand {
        widgets.insert(
            "hand".to_string(),
            json!({
                "id": "hand", "type": "holder",
                "onEnter": { "activeFace": 1 }, "onLeave": { "activeFace": 0 },
                "dropOffsetX": 10, "dropOffsetY": 14, "stackOffsetX": 40,
                "childrenPerOwner": true, "dropShadow": true, "hidePlayerCursors": true,
                "text": "Your hand",
                "x": 50, "y": 820, "width": 1500, "height": 180
            }),
        );
    }

    let seat_count = hand_colors.len();
    let seat_pitch = 155i64.min(1580 / seat_count.max(1) as i64);
    let seat_offset = (1600 - seat_count as i64 * seat_pitch) / 2;
    for (idx, color_name) in hand_colors.iter().enumerate() {
        let hex = player_color(color_name);
        widgets.insert(
            format!("seat-{}", idx + 1),
            json!({
                "id": format!("seat-{}", idx + 1),
                "type": "seat",
                "index": idx + 1,
                "x": seat_offset + idx as i64 * seat_pitch,
                "y": 5,
                "width": seat_pitch - 10,
                "height": 40,
                "color": hex,
                "colorEmpty": hex,
                "hideWhenUnused": true
            }),
        );
    }

    let mut info = workshop;
    info.insert("importerTemp".to_string(), Value::String("TTS".to_string()));
    info.insert("importerTime".to_string(), Value::from(now_ms()));
    if let Some(name) = save_json
        .get("SaveName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        info.insert("name".to_string(), Value::String(name.to_string()));
    }
    if !ctx.warnings.is_empty() {
        if ctx.suppressed > 0 {
            ctx.warnings.push(format!(
                "{} more note{} not listed here.",
                ctx.suppressed,
                if ctx.suppressed > 1 { "s are" } else { " is" }
            ));
        }
        info.insert(
            "importerWarnings".to_string(),
            Value::Array(ctx.warnings.into_iter().map(Value::String).collect()),
        );
    }

    widgets.insert(
        "_meta".to_string(),
        json!({ "info": info, "version": updater::VERSION }),
    );
    Ok(Value::Object(widgets))
}

pub async fn from_zip(buffer: &[u8], http: &reqwest::Client) -> Result<Value, AppError> {
    let entries = zip_util::list_entries(buffer)
        .map_err(|e| AppError::user(404, format!("Invalid TTS ZIP: {e}")))?;
    let mut json_val = json!({});
    for name in entries.keys() {
        if name.ends_with(".json") {
            let raw = zip_util::read_string(buffer, name, crate::importers::MAX_JSON_BYTES)
                .map_err(|e| AppError::user(403, e.to_string()))?;
            json_val = serde_json::from_str(&raw)?;
        }
    }
    convert_tts(json_val, Map::new(), http).await
}

fn plain_text(text: &str) -> String {
    let stripped = BBCODE_RE.replace_all(text, "");
    let bullets = stripped.replace("[*]", "- ").replace('\r', "");
    let collapsed = MULTI_NL_RE.replace_all(&bullets, "\n\n").trim().to_string();
    if collapsed.chars().count() > 800 {
        let cut: String = collapsed.chars().take(800).collect();
        format!("{}…", cut.trim_end())
    } else {
        collapsed
    }
}

async fn workshop_meta(link: &str, config: &Config, http: &reqwest::Client) -> Map<String, Value> {
    let Some(id) = is_tts_link(link) else {
        return Map::new();
    };
    let Ok(details) = published_file_details(&id, http).await else {
        return Map::new();
    };

    let mut meta = Map::new();
    meta.insert(
        "attribution".to_string(),
        Value::String(format!(
            "Imported from the Tabletop Simulator Steam Workshop:\nhttps://steamcommunity.com/sharedfiles/filedetails/?id={id}"
        )),
    );
    if let Some(title) = details.get("title").and_then(Value::as_str) {
        meta.insert("name".to_string(), Value::String(title.to_string()));
    }
    if let Some(preview) = details.get("preview_url").and_then(Value::as_str) {
        let secure = preview
            .strip_prefix("http:")
            .map(|r| format!("https:{r}"))
            .unwrap_or_else(|| preview.to_string());
        let sep = if secure.contains('?') { '&' } else { '?' };
        let thumb_url = format!("{secure}{sep}imw=400&imh=400&ima=fit&impolicy=Letterbox");
        if let Ok(resp) = http
            .get(&thumb_url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            if let Ok(bytes) = resp.bytes().await {
                if bytes.len() <= 20_000_000 {
                    if let Ok(asset_name) = store_asset_if_missing(config, &bytes) {
                        meta.insert(
                            "image".to_string(),
                            Value::String(format!("/assets/{asset_name}")),
                        );
                    }
                }
            }
        }
    }
    if let Some(desc) = details.get("description").and_then(Value::as_str) {
        let pt = plain_text(desc);
        if !pt.is_empty() {
            meta.insert("description".to_string(), Value::String(pt));
        }
    }
    meta
}

pub async fn from_bson(
    content: &[u8],
    link: Option<&str>,
    config: &Config,
    http: &reqwest::Client,
) -> Result<Map<String, Value>, AppError> {
    let doc = bson::Document::from_reader(&mut std::io::Cursor::new(content))
        .map_err(|e| AppError::user(404, format!("Invalid TTS BSON: {e}")))?;
    let json_val: Value = bson::Bson::Document(doc).into();
    let meta = match link {
        Some(l) => workshop_meta(l, config, http).await,
        None => Map::new(),
    };
    let converted = convert_tts(json_val, meta, http).await?;
    let mut tts_map = Map::new();
    tts_map.insert("0.json".to_string(), converted);
    let mut out = Map::new();
    out.insert("TTS".to_string(), Value::Object(tts_map));
    Ok(out)
}
