use regex::Regex;
use std::sync::LazyLock;

static COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^<!--.*?-->").expect("valid comment regex"));
static PI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^<\?.*?\?>").expect("valid pi regex"));
static DOCTYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^<!doctype\s+(?:[a-zA-Z_][\w.-]*:)?svg[^\[>]*(?:\[(?:[^\]"']|"[^"]*"|'[^']*')*\][^>]*)?>"#)
        .expect("valid doctype regex")
});
static SVG_ROOT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^<(?:[a-zA-Z_][\w.-]*:)?svg[\s/>]").expect("valid svg regex")
});

fn matches_bytes(content: &[u8], offset: usize, sig: &[u8]) -> bool {
    content
        .get(offset..offset + sig.len())
        .is_some_and(|slice| slice == sig)
}

fn iso_brand_mime(brand: &str) -> Option<&'static str> {
    match brand {
        "avif" | "avis" => Some("image/avif"),
        "heic" | "heix" => Some("image/heic"),
        "mif1" => Some("image/heif"),
        "isom" | "iso2" | "mp41" | "mp42" | "M4V" => Some("video/mp4"),
        "M4A" => Some("audio/mp4"),
        _ => None,
    }
}

fn is_bmp(content: &[u8]) -> bool {
    if !matches_bytes(content, 0, b"BM") || content.len() < 18 {
        return false;
    }
    let dib_size = u32::from_le_bytes([content[14], content[15], content[16], content[17]]);
    matches!(dib_size, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124)
}

/// Checks whether `content` begins (after XML comments, PIs, and SVG doctype) with `<svg`.
/// Mirrors `isSVG()` in `server/assettype.mjs` so arbitrary HTML uploads cannot gain `image/svg+xml`.
fn is_svg(content: &[u8]) -> bool {
    let window = &content[..content.len().min(65_536)];
    let text = String::from_utf8_lossy(window);
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();

    loop {
        let skipped = COMMENT_RE
            .find(rest)
            .or_else(|| PI_RE.find(rest))
            .or_else(|| DOCTYPE_RE.find(rest));
        match skipped {
            Some(m) => {
                rest = rest[m.end()..].trim_start();
            }
            None => return SVG_ROOT_RE.is_match(rest),
        }
    }
}

/// Sniff the `Content-Type` of a content-addressed asset buffer, matching `server/assettype.mjs`.
pub fn content_type(content: &[u8]) -> Option<&'static str> {
    if content.len() < 4 {
        return None;
    }

    if matches_bytes(content, 4, b"ftyp") && content.len() >= 12 {
        let brand_raw: String = content[8..12].iter().map(|&b| b as char).collect();
        let brand = brand_raw.trim_end_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
        if let Some(mime) = iso_brand_mime(brand) {
            return Some(mime);
        }
    }

    // Order matches `signatures` in `server/assettype.mjs`: JPEG before MP3, RIFF checked specifically.
    if matches_bytes(content, 0, &[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if matches_bytes(
        content,
        0,
        &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
    ) {
        return Some("image/png");
    }
    if matches_bytes(content, 0, b"GIF8") {
        return Some("image/gif");
    }
    if matches_bytes(content, 0, b"RIFF") && matches_bytes(content, 8, b"WEBP") {
        return Some("image/webp");
    }
    if matches_bytes(content, 0, b"RIFF") && matches_bytes(content, 8, b"WAVE") {
        return Some("audio/wav");
    }
    if is_bmp(content) {
        return Some("image/bmp");
    }
    if matches_bytes(content, 0, b"OggS") {
        return Some("audio/ogg");
    }
    if matches_bytes(content, 0, b"fLaC") {
        return Some("audio/flac");
    }
    if matches_bytes(content, 0, &[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    if matches_bytes(content, 0, b"ID3") || (content[0] == 0xff && (content[1] & 0xe0) == 0xe0) {
        return Some("audio/mpeg");
    }
    if is_svg(content) {
        return Some("image/svg+xml");
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_image_and_audio_types() {
        assert_eq!(content_type(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(
            content_type(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
            Some("image/png")
        );
        assert_eq!(content_type(b"GIF89a"), Some("image/gif"));
        assert_eq!(
            content_type(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(content_type(b"RIFF\x00\x00\x00\x00WAVE"), Some("audio/wav"));
        assert_eq!(content_type(b"OggS\x00\x00"), Some("audio/ogg"));
        assert_eq!(content_type(b"fLaC\x00\x00"), Some("audio/flac"));
        assert_eq!(content_type(b"ID3\x03\x00\x00"), Some("audio/mpeg"));
        assert_eq!(content_type(&[0xff, 0xfb, 0x90, 0x00]), Some("audio/mpeg"));
        assert_eq!(
            content_type(b"\x00\x00\x00\x18ftypavif"),
            Some("image/avif")
        );
        assert_eq!(content_type(b"\x00\x00\x00\x18ftypisom"), Some("video/mp4"));
    }

    #[test]
    fn svg_requires_svg_root_element() {
        assert_eq!(
            content_type(b"<?xml version=\"1.0\"?><!-- comment --><svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            Some("image/svg+xml")
        );
        assert_eq!(
            content_type(b"<svg:svg xmlns:svg=\"http://www.w3.org/2000/svg\"/>"),
            Some("image/svg+xml")
        );
        assert_eq!(
            content_type(b"<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\"><svg/>"),
            Some("image/svg+xml")
        );
        assert_eq!(
            content_type(b"<html><script>alert(1)</script></html>"),
            None
        );
        assert_eq!(content_type(b"abc"), None);
    }
}
