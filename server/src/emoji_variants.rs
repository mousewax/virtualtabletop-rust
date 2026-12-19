use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

static EMOJI_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^emoji_u([0-9a-f]{4,5}(?:_[0-9a-f]{4,5})*)\.svg$").expect("valid emoji regex")
});
static SKIN_TONE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^1f3f[b-f]$").expect("valid skin tone regex"));

/// Reads skin-tone emoji variants from `<root>/assets/noto-emoji`, matching
/// `readEmojiVariants()` in `server/emojivariants.mjs`.
pub fn read_emoji_variants(directory: &Path) -> Vec<String> {
    if !directory.exists() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| {
            let caps = EMOJI_FILE_RE.captures(&name)?;
            let sequence = caps.get(1)?.as_str();
            let parts: Vec<&str> = sequence.split('_').collect();
            if !parts.iter().any(|cp| SKIN_TONE_RE.is_match(cp)) {
                return None;
            }
            let normalized = parts
                .iter()
                .filter_map(|cp| u32::from_str_radix(cp, 16).ok())
                .map(|val| format!("{val:04x}"))
                .collect::<Vec<_>>()
                .join("_");
            Some(normalized)
        })
        .collect()
}
