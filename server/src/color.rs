use std::sync::LazyLock;

use rand::Rng;
use regex::Regex;
use serde_json::{Map, Value};

static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#([A-Fa-f0-9]{6})$").expect("valid hex color regex"));

/// Matches `toHex()` in `client/js/color.js` on the server (no DOM).
pub fn to_hex(input: &str) -> &str {
    if HEX_RE.is_match(input) {
        input
    } else {
        "#000000"
    }
}

/// Matches `toRGBArray()` in `client/js/color.js`.
pub fn to_rgb_array(input: &str) -> [u8; 3] {
    let hex = to_hex(input);
    let r = u8::from_str_radix(&hex[1..3], 16).unwrap_or(0);
    let g = u8::from_str_radix(&hex[3..5], 16).unwrap_or(0);
    let b = u8::from_str_radix(&hex[5..7], 16).unwrap_or(0);
    [r, g, b]
}

/// Matches `randomHue(startingColors)` in `client/js/color.js` for server-side player colors.
pub fn random_hue(players: &Map<String, Value>) -> String {
    let mut rng = rand::thread_rng();
    let mut hues: Vec<f64> = Vec::new();

    for value in players.values() {
        let color_str = value.as_str().unwrap_or("");
        let [r8, g8, b8] = to_rgb_array(color_str);
        let r = f64::from(r8) / 255.0;
        let g = f64::from(g8) / 255.0;
        let b = f64::from(b8) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        if d < 0.25 {
            continue;
        }
        let h = if (max - r).abs() < f64::EPSILON {
            (360.0 + (g - b) * 60.0 / d) % 360.0
        } else if (max - g).abs() < f64::EPSILON {
            120.0 + (b - r) * 60.0 / d
        } else {
            240.0 + (r - g) * 60.0 / d
        };
        hues.push(h);
    }

    let hue = if hues.is_empty() {
        rng.gen::<f64>() * 360.0
    } else {
        hues.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let gaps: Vec<f64> = hues
            .iter()
            .enumerate()
            .map(|(i, h)| {
                if i + 1 != hues.len() {
                    hues[i + 1] - h
                } else {
                    hues[0] + 360.0 - h
                }
            })
            .collect();
        let (max_idx, &gap) =
            gaps.iter().enumerate().fold(
                (0, &gaps[0]),
                |(bi, bv), (i, v)| {
                    if v > bv {
                        (i, v)
                    } else {
                        (bi, bv)
                    }
                },
            );
        (rng.gen::<f64>() * gap / 3.0 + hues[max_idx] + gap / 3.0) % 360.0
    };

    let v = [240.0_f64, 220.0, 120.0, 200.0, 240.0, 240.0];
    let lo_idx = (hue / 60.0).floor() as usize % 6;
    let hi_idx = (hue / 60.0).ceil() as usize % 6;
    let frac = hue % 60.0;
    let value = v[lo_idx] * (60.0 - frac) / 60.0 + v[hi_idx] * frac / 60.0;

    let channel = |n: f64| -> u8 {
        let k = (n + hue / 30.0) % 12.0;
        let c = 0.5 - 0.5 * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        // PARITY: JS Math.round rounds .5 towards +infinity (value * c >= 0 here).
        (value * c + 0.5).floor().clamp(0.0, 255.0) as u8
    };

    format!(
        "#{:02x}{:02x}{:02x}",
        channel(0.0),
        channel(8.0),
        channel(4.0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hue_returns_valid_hex() {
        let mut players = Map::new();
        players.insert("Alice".to_string(), Value::String("#ff0000".to_string()));
        players.insert("Bob".to_string(), Value::String("#0000ff".to_string()));
        let color = random_hue(&players);
        assert!(HEX_RE.is_match(&color), "invalid color {color}");
    }
}
