use serde_json::{Map, Value};

pub const DEFAULT_VIEWPORT_WIDTH: i64 = 1600;
pub const DEFAULT_VIEWPORT_HEIGHT: i64 = 1000;
pub const MIN_BOARD_SIZE: i64 = 100;
pub const MAX_BOARD_SIZE: i64 = 10_000;

/// JS-like numeric coercion for `boardDimension()` in `client/js/calculateLayout.js`.
fn js_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

/// JS `Math.round()` (rounds `.5` toward `+infinity`).
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

fn board_dimension(value: Option<&Value>, fallback: i64) -> i64 {
    let Some(v) = value else {
        return fallback;
    };
    let rounded = js_round(js_number(v));
    if !rounded.is_finite() || rounded == 0.0 {
        return fallback;
    }
    (rounded as i64).clamp(MIN_BOARD_SIZE, MAX_BOARD_SIZE)
}

/// Matches `normalizeBoardSize()` in `client/js/calculateLayout.js`.
pub fn normalize_board_size(board_size: Option<&Value>) -> Option<(i64, i64)> {
    let obj = board_size?.as_object()?;
    let width = board_dimension(obj.get("width"), DEFAULT_VIEWPORT_WIDTH);
    let height = board_dimension(obj.get("height"), DEFAULT_VIEWPORT_HEIGHT);
    Some((width, height))
}

/// Normalize `_meta.gameSettings.boardSize` in place and return an optional player error message
/// if it had to be clamped or removed, matching `Room.normalizeGameSettings()`.
pub fn normalize_game_settings(game_settings: &mut Map<String, Value>) -> Option<String> {
    if !game_settings.contains_key("boardSize") {
        return None;
    }

    let orig = game_settings.get("boardSize").cloned();
    let orig_w = orig.as_ref().and_then(|v| v.get("width"));
    let orig_h = orig.as_ref().and_then(|v| v.get("height"));

    let normalized = normalize_board_size(orig.as_ref());
    let changed = match normalized {
        None => true,
        Some((w, h)) => {
            let ow = orig_w.map(js_number).unwrap_or(f64::NAN);
            let oh = orig_h.map(js_number).unwrap_or(f64::NAN);
            ow != w as f64 || oh != h as f64
        }
    };

    match normalized {
        Some((w, h)) => {
            let mut bs = Map::new();
            bs.insert("width".to_string(), Value::from(w));
            bs.insert("height".to_string(), Value::from(h));
            game_settings.insert("boardSize".to_string(), Value::Object(bs));
        }
        None => {
            game_settings.shift_remove("boardSize");
        }
    }

    if changed {
        let replacement = match normalized {
            Some((w, h)) => format!("{w}x{h}"),
            None => "the default".to_string(),
        };
        Some(format!(
            "The board size has to be between {MIN_BOARD_SIZE} and {MAX_BOARD_SIZE} - using {replacement} instead."
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clamps_and_normalizes_board_size() {
        let mut gs = json!({ "boardSize": { "width": 50, "height": 99999 } })
            .as_object()
            .unwrap()
            .clone();
        let err = normalize_game_settings(&mut gs);
        assert!(err.is_some());
        assert_eq!(gs["boardSize"]["width"], 100);
        assert_eq!(gs["boardSize"]["height"], 10000);

        let mut ok_gs = json!({ "boardSize": { "width": 1600, "height": 1000 } })
            .as_object()
            .unwrap()
            .clone();
        assert!(normalize_game_settings(&mut ok_gs).is_none());
    }
}
