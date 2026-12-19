use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::logging;

const ROOM_HTML: &str = "client/room.html";
const EDITOR_HTML: &str = "client/editor.html";
const FFLATE_JS: &str = "node_modules/fflate/umd/index.js";
const SYMBOLS_JSON: &str = "assets/fonts/symbols.json";

/// Order matches `CLIENT_CSS` in `server/minify.mjs` — do not sort.
const CLIENT_CSS: &[&str] = &[
    "client/css/layout.css",
    "client/css/overlays/misc.css",
    "client/css/overlays/players.css",
    "client/css/overlays/states.css",
    "client/css/overlays/serverrestart.css",
    "client/css/overlays/status.css",
    "client/css/overlays/about.css",
    "client/css/overlays/welcome.css",
    "client/css/widgets/basicwidget.css",
    "client/css/widgets/imagewidget.css",
    "client/css/widgets/button.css",
    "client/css/widgets/canvas.css",
    "client/css/widgets/card.css",
    "client/css/widgets/classes.css",
    "client/css/widgets/deck.css",
    "client/css/widgets/dice.css",
    "client/css/widgets/holder.css",
    "client/css/widgets/label.css",
    "client/css/widgets/line.css",
    "client/css/widgets/pile.css",
    "client/css/widgets/scoreboard.css",
    "client/css/widgets/seat.css",
    "client/css/widgets/spinner.css",
    "client/css/widgets/timer.css",
    "client/css/fonts.css",
    "client/css/custom.css",
];

/// Order matches `CLIENT_JS` in `server/minify.mjs` — do not sort.
const CLIENT_JS: &[&str] = &[
    "node_modules/dompurify/dist/purify.js",
    "client/js/domhelpers.js",
    "client/js/calculateLayout.js",
    "client/js/connection.js",
    "client/js/publiclibrary.js",
    "client/js/statecache.js",
    "client/js/overlays/status.js",
    "client/js/deltamonitor.js",
    "client/js/serverstate.js",
    "client/js/legacymoderegistry.js",
    "client/js/legacymodes.js",
    "client/js/geometry.js",
    "client/js/compute.js",
    "client/js/expression.js",
    "client/js/overlaystate.js",
    "client/js/mousehandling.js",
    "client/js/zoom.js",
    "client/js/tracing.js",
    "client/js/statemanaged.js",
    "client/js/color.js",
    "client/js/symbols.js",
    "client/js/emojivariants.js",
    "client/js/audio.js",
    "client/js/overlays/players.js",
    "client/js/overlays/states.js",
    "client/js/overlays/welcome.js",
    "client/js/widgets/widget.js",
    "client/js/widgets/imagewidget.js",
    "client/js/widgets/basicwidget.js",
    "client/js/widgets/button.js",
    "client/js/widgets/canvas.js",
    "client/js/widgets/card.js",
    "client/js/widgets/deck.js",
    "client/js/widgets/dice.js",
    "client/js/widgets/holder.js",
    "client/js/widgets/label.js",
    "client/js/widgets/line.js",
    "client/js/widgets/pile.js",
    "client/js/widgets/scoreboard.js",
    "client/js/widgets/seat.js",
    "client/js/widgets/spinner.js",
    "client/js/widgets/timer.js",
    "client/js/main.js",
];

/// Order matches `EDITOR_CSS` in `server/minify.mjs` — do not sort.
const EDITOR_CSS: &[&str] = &[
    "client/css/editor/layout.css",
    "client/css/editor/toolbar.css",
    "client/css/editor/dragtoolbar.css",
    "client/css/editor/sidebar.css",
    "client/css/editor/sidebarModules.css",
    "client/css/editor/sidebarProperties.css",
    "client/css/editor/propertyInputs.css",
    "client/css/editor/deckeditor.css",
    "client/css/editor/controls/routine.css",
    "client/css/editor/controls/selectionbar.css",
    "client/css/editor/controls/popup.css",
    "client/css/editor/controls/events.css",
    "client/css/editmode.css",
    "client/css/jsonedit.css",
    "client/css/tracing.css",
];

/// Order matches `EDITOR_JS` in `server/minify.mjs` — do not sort.
const EDITOR_JS: &[&str] = &[
    "client/js/editor/layout.js",
    "client/js/editor/selection.js",
    "client/js/editor/toolbarButton.js",
    "client/js/editor/toolbar/new.js",
    "client/js/editor/toolbar/save.js",
    "client/js/editor/toolbar/darkmode.js",
    "client/js/editor/toolbar/zoomout.js",
    "client/js/editor/toolbar/display.js",
    "client/js/editor/toolbar/fullscreen.js",
    "client/js/editor/toolbar/close.js",
    "client/js/editor/toolbar/undo.js",
    "client/js/editor/toolbar/selectmode.js",
    "client/js/editor/toolbar/add.js",
    "client/js/editor/toolbar/delete.js",
    "client/js/editor/toolbar/align.js",
    "client/js/editor/toolbar/group.js",
    "client/js/editor/toolbar/grid.js",
    "client/js/editor/toolbar/deckeditor.js",
    "client/js/editor/toolbar/tutorials.js",
    "client/js/editor/toolbar/wiki.js",
    "client/js/editor/toolbar/feedback.js",
    "client/js/editor/dragButton.js",
    "client/js/editor/dragbuttons/drag.js",
    "client/js/editor/dragbuttons/settings.js",
    "client/js/editor/dragbuttons/clone.js",
    "client/js/editor/dragbuttons/spacing.js",
    "client/js/editor/dragbuttons/rotate.js",
    "client/js/editor/dragbuttons/move.js",
    "client/js/editor/dragbuttons/resize.js",
    "client/js/editor/sidebarModule.js",
    "client/js/editor/propertyInputs.js",
    "client/js/editor/legacyModeWarning.js",
    "client/js/editor/controls/selectionbar.js",
    "client/js/editor/controls/widgetselection.js",
    "client/js/editor/cssEditor.js",
    "client/js/editor/sidebar/properties.js",
    "client/js/editor/sidebar/undo.js",
    "client/js/editor/sidebar/json.js",
    "client/js/editor/sidebar/assets.js",
    "client/js/editor/sidebar/toolbox.js",
    "client/js/editor/sidebar/gameSettings.js",
    "client/js/editor/sidebar/widgets.js",
    "client/js/editor/deckeditor.js",
    "client/js/editor/controls/routine.js",
    "client/js/editor/controls/popup.js",
    "client/js/editor/controls/events.js",
    "client/js/editmode.js",
    "client/js/jsonedit.js",
    "client/js/traceviewer.js",
    "validator/validate_gamefile.js",
];

static IMPORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^import\s+[^;]+;\r?\n").expect("valid import regex"));
static EXPORT_REEXPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^export\s*(?:\*|\{[^}]*\})[^;\n]*;?\r?\n").expect("valid re-export regex")
});
static EXPORT_DECL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^export\s+(?:(?:async\s+)?(?:function|class|const|let|var)\b)")
        .expect("valid export decl regex")
});
static EXPORT_DEFAULT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export\b.*").expect("valid export default regex"));
static EDITOR_CSS_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["']\s*//\*\*\*\s*CSS\s*\*\*\*//\s*["']"#).expect("valid editor css marker")
});
static EDITOR_HTML_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["']\s*//\*\*\*\s*HTML\s*\*\*\*//\s*["']"#).expect("valid editor html marker")
});

const CACHE_FORMAT: u32 = 2;
const CACHE_ENTRIES: usize = 5;
const BROTLI_QUALITY: u32 = 6;
const BROTLI_LGWIN: u32 = 22;

#[derive(Clone)]
pub struct Bundles {
    pub room_html: Bytes,
    pub room_html_gz: Bytes,
    pub room_html_br: Bytes,
    pub room_html_etag: String,
    pub editor_js: Bytes,
    pub editor_js_gz: Bytes,
    pub editor_js_br: Bytes,
    pub editor_js_etag: String,
    pub fflate_js: Bytes,
    pub fflate_js_gz: Bytes,
    pub fflate_js_br: Bytes,
    pub fflate_js_etag: String,
    pub symbols_json_gz: Bytes,
    pub symbols_json_br: Bytes,
    pub symbols_json_etag: String,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    format: u32,
    key: String,
    sizes: CacheSizes,
}

#[derive(Serialize, Deserialize)]
struct CacheSizes {
    #[serde(rename = "room.html")]
    room_html: usize,
    #[serde(rename = "room.html.gz")]
    room_html_gz: usize,
    #[serde(rename = "room.html.br")]
    room_html_br: usize,
    #[serde(rename = "edit.js")]
    editor_js: usize,
    #[serde(rename = "edit.js.gz")]
    editor_js_gz: usize,
    #[serde(rename = "edit.js.br")]
    editor_js_br: usize,
    #[serde(rename = "fflate.js")]
    fflate_js: usize,
    #[serde(rename = "fflate.js.gz")]
    fflate_js_gz: usize,
    #[serde(rename = "fflate.js.br")]
    fflate_js_br: usize,
    #[serde(rename = "symbols.json.gz")]
    symbols_json_gz: usize,
    #[serde(rename = "symbols.json.br")]
    symbols_json_br: usize,
    #[serde(rename = "symbols.json.etag")]
    symbols_json_etag: String,
}

impl Bundles {
    /// Load bundles from `save/minify-cache/` or build them in-process.
    pub fn build_or_load(config: &Config) -> Result<Self> {
        let minify_js = config.get_bool("minifyJavascript");
        if minify_js {
            logging::log(
                "WARNING - Client bundles: minifyJavascript is enabled, but pure-Rust JS/CSS/HTML minification is not yet configured; serving unminified gzipped bundles.",
            );
        }

        let cache_dir = config.directory("save").join("minify-cache");
        let cache_key = match compute_cache_key(config, minify_js) {
            Ok(k) => Some(k),
            Err(err) => {
                logging::log(&format!(
                    "WARNING - Client bundles: cache key failed ({err}), building in memory"
                ));
                None
            }
        };

        if let Some(ref key) = cache_key {
            let short = &key[..8];
            let entry_dir = cache_dir.join(key);
            if entry_dir.join("entry.json").exists() {
                match load_from_cache(&entry_dir, key) {
                    Ok(bundles) => {
                        logging::log(&format!("Client bundles: cache hit {short}"));
                        return Ok(bundles);
                    }
                    Err(err) => {
                        logging::log(&format!(
                            "WARNING - Client bundles: discarding cache entry {short} ({err})"
                        ));
                    }
                }
            }
        }

        let started = std::time::Instant::now();
        let bundles = build_bundles(config)?;
        let elapsed = started.elapsed().as_secs_f32();

        if let Some(ref key) = cache_key {
            let short = &key[..8];
            if fs::create_dir_all(&cache_dir).is_ok() {
                match store_in_cache(&cache_dir, key, &bundles) {
                    Ok(()) => logging::log(&format!(
                        "Client bundles: cache miss, built in {elapsed:.1} s, stored as {short}"
                    )),
                    Err(err) => logging::log(&format!(
                        "WARNING - Client bundles: cache miss, built in {elapsed:.1} s, could not be stored ({err})"
                    )),
                }
                if let Err(err) = prune_cache(&cache_dir) {
                    logging::log(&format!(
                        "WARNING - Client bundles: could not prune the cache ({err})"
                    ));
                }
            }
        }

        Ok(bundles)
    }
}

fn build_bundles(config: &Config) -> Result<Bundles> {
    let root = config.root();

    // Room HTML bundle
    let server_name = config.get_str("serverName");
    let external_url = config.get_str("externalURL");
    let url_prefix = config.get_str("urlPrefix");
    let client_config_json = serde_json::to_string(&config.client_config())?;

    let room_css = strip_css_comments(&concat_files(root, CLIENT_CSS, "")?);
    let room_js = concat_js(root, CLIENT_JS, false)?;

    let mut room_html = read_text(root, ROOM_HTML)?;
    room_html = room_html.replace(" /*** TITLE ***/ ", &server_name);
    room_html = room_html.replace(" /*** EXTERNAL_URL ***/ ", &external_url);
    room_html = room_html.replace(" /*** URL_PREFIX ***/ ", &url_prefix);
    // Replace only the first occurrence of each inline asset marker (matching JS String.replace).
    room_html = room_html.replacen(" /*** CSS ***/ ", &room_css, 1);
    room_html = room_html.replacen(
        " //*** CONFIG ***// ",
        &format!("const config = {client_config_json};"),
        1,
    );
    room_html = room_html.replacen(" //*** JS ***// ", &room_js, 1);

    // Editor JS bundle
    let editor_css = strip_css_comments(&concat_files(root, EDITOR_CSS, "\n")?);
    let editor_html = read_text(root, EDITOR_HTML)?;
    let mut editor_js = concat_js(root, EDITOR_JS, true)?;

    let editor_css_literal = escape_js_template_literal(&editor_css);
    editor_js = EDITOR_CSS_MARKER_RE
        .replace(&editor_js, |_caps: &Captures| editor_css_literal.as_str())
        .into_owned();
    let editor_html_literal = escape_js_template_literal(&editor_html);
    editor_js = EDITOR_HTML_MARKER_RE
        .replace(&editor_js, |_caps: &Captures| editor_html_literal.as_str())
        .into_owned();

    let fflate_bytes = read_bytes(root, FFLATE_JS)?;
    let symbols_bytes = read_bytes(root, SYMBOLS_JSON)?;

    let room_html_bytes = Bytes::from(room_html.into_bytes());
    let editor_js_bytes = Bytes::from(editor_js.into_bytes());
    let fflate_js_bytes = Bytes::from(fflate_bytes);

    let room_html_gz = gzip_bytes(&room_html_bytes)?;
    let room_html_br = brotli_bytes(&room_html_bytes)?;
    let room_html_etag = weak_etag(&room_html_bytes);
    let editor_js_gz = gzip_bytes(&editor_js_bytes)?;
    let editor_js_br = brotli_bytes(&editor_js_bytes)?;
    let editor_js_etag = weak_etag(&editor_js_bytes);
    let fflate_js_gz = gzip_bytes(&fflate_js_bytes)?;
    let fflate_js_br = brotli_bytes(&fflate_js_bytes)?;
    let fflate_js_etag = weak_etag(&fflate_js_bytes);
    let symbols_json_gz = gzip_bytes(&symbols_bytes)?;
    let symbols_json_br = brotli_bytes(&symbols_bytes)?;
    let symbols_json_etag = weak_etag(&symbols_bytes);

    Ok(Bundles {
        room_html: room_html_bytes,
        room_html_gz,
        room_html_br,
        room_html_etag,
        editor_js: editor_js_bytes,
        editor_js_gz,
        editor_js_br,
        editor_js_etag,
        fflate_js: fflate_js_bytes,
        fflate_js_gz,
        fflate_js_br,
        fflate_js_etag,
        symbols_json_gz,
        symbols_json_br,
        symbols_json_etag,
    })
}

fn escape_js_template_literal(raw: &str) -> String {
    // PARITY: Node strips CSS/HTML comments via clean-css / html-minifier-terser before wrapping
    // them in backticks. Escaping `\`, `` ` ``, and `${` preserves exact runtime strings safely.
    let escaped = raw
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "\\${");
    format!("`{escaped}`")
}

fn read_bytes(root: &Path, rel: &str) -> Result<Vec<u8>> {
    let path = root.join(rel);
    fs::read(&path).with_context(|| format!("failed to read {}", path.display()))
}

fn read_text(root: &Path, rel: &str) -> Result<String> {
    let path = root.join(rel);
    fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))
}

fn concat_files(root: &Path, files: &[&str], sep: &str) -> Result<String> {
    let mut parts = Vec::with_capacity(files.len());
    for file in files {
        parts.push(read_text(root, file)?);
    }
    Ok(parts.join(sep))
}

/// Remove `/* ... */` CSS comments while preserving quoted string literals.
/// Keeps the client-side container-query fallback parser free of comment text inside preludes.
fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == q {
                quote = None;
            }
            continue;
        }

        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            out.push(ch);
            continue;
        }

        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for c in chars.by_ref() {
                if prev == '*' && c == '/' {
                    break;
                }
                prev = c;
            }
            continue;
        }

        out.push(ch);
    }

    out
}

fn remove_import_statements(js: &str) -> String {
    IMPORT_RE.replace_all(js, "").into_owned()
}

fn remove_export_statements(js: &str) -> String {
    let without_reexports = EXPORT_REEXPORT_RE.replace_all(js, "");
    let stripped = EXPORT_DECL_RE
        .replace_all(&without_reexports, |caps: &Captures| {
            caps.get(0)
                .map(|m| m.as_str().trim_start_matches("export").trim_start())
                .unwrap_or("")
                .to_string()
        })
        .into_owned();

    for m in EXPORT_DEFAULT_RE.find_iter(&stripped) {
        logging::log(&format!(
            "ERROR - JS minification - cannot remove \"{}\" from the client bundle",
            m.as_str().trim()
        ));
    }
    stripped
}

fn concat_js(root: &Path, files: &[&str], keep_exports: bool) -> Result<String> {
    let mut parts = Vec::with_capacity(files.len());
    for file in files {
        let content = read_text(root, file)?;
        let no_imports = remove_import_statements(&content);
        if keep_exports {
            parts.push(no_imports);
        } else {
            parts.push(remove_export_statements(&no_imports));
        }
    }
    Ok(parts.join("\n"))
}

fn gzip_bytes(input: &[u8]) -> Result<Bytes> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(input)?;
    Ok(Bytes::from(encoder.finish()?))
}

fn brotli_bytes(input: &[u8]) -> Result<Bytes> {
    let mut out = Vec::new();
    {
        let mut encoder =
            brotli::CompressorWriter::new(&mut out, 4096, BROTLI_QUALITY, BROTLI_LGWIN);
        encoder.write_all(input)?;
    }
    Ok(Bytes::from(out))
}

fn weak_etag(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let hex_full = hex::encode(digest);
    format!("W/\"{}\"", &hex_full[..16])
}

fn stamp(hasher: &mut Sha256, s: &str) {
    hasher.update(s.as_bytes());
    hasher.update([0u8]);
}

fn compute_cache_key(config: &Config, minify_js: bool) -> Result<String> {
    let mut hasher = Sha256::new();

    // Separate namespace from Node's minify-cache entries so the two servers never collide.
    stamp(&mut hasher, &format!("rust-bundle-format {CACHE_FORMAT}"));
    stamp(
        &mut hasher,
        &format!("serverName {}", config.get_str("serverName")),
    );
    stamp(
        &mut hasher,
        &format!("externalURL {}", config.get_str("externalURL")),
    );
    stamp(
        &mut hasher,
        &format!("urlPrefix {}", config.get_str("urlPrefix")),
    );
    stamp(&mut hasher, &format!("minifyJavascript {minify_js}"));
    stamp(
        &mut hasher,
        &format!(
            "clientConfig {}",
            serde_json::to_string(&config.client_config())?
        ),
    );

    let root = config.root();
    let all_groups: [&[&str]; 6] = [
        &[ROOM_HTML],
        CLIENT_CSS,
        CLIENT_JS,
        &[EDITOR_HTML],
        EDITOR_CSS,
        EDITOR_JS,
    ];
    for group in all_groups {
        for file in group {
            stamp(&mut hasher, file);
            hasher.update(read_bytes(root, file)?);
            stamp(&mut hasher, "");
        }
    }
    for file in [FFLATE_JS, SYMBOLS_JSON] {
        stamp(&mut hasher, file);
        hasher.update(read_bytes(root, file)?);
        stamp(&mut hasher, "");
    }

    Ok(hex::encode(hasher.finalize()))
}

fn load_from_cache(entry_dir: &Path, expected_key: &str) -> Result<Bundles> {
    let entry: CacheEntry = serde_json::from_slice(&fs::read(entry_dir.join("entry.json"))?)?;
    if entry.format != CACHE_FORMAT || entry.key != expected_key {
        anyhow::bail!("entry was written for a different build");
    }

    let read_checked = |name: &str, expected_len: usize| -> Result<Bytes> {
        let data = fs::read(entry_dir.join(name))?;
        if data.len() != expected_len {
            anyhow::bail!("{name} is {} bytes instead of {expected_len}", data.len());
        }
        Ok(Bytes::from(data))
    };

    let room_html = read_checked("room.html", entry.sizes.room_html)?;
    let room_html_gz = read_checked("room.html.gz", entry.sizes.room_html_gz)?;
    let room_html_br = read_checked("room.html.br", entry.sizes.room_html_br)?;
    let editor_js = read_checked("edit.js", entry.sizes.editor_js)?;
    let editor_js_gz = read_checked("edit.js.gz", entry.sizes.editor_js_gz)?;
    let editor_js_br = read_checked("edit.js.br", entry.sizes.editor_js_br)?;
    let fflate_js = read_checked("fflate.js", entry.sizes.fflate_js)?;
    let fflate_js_gz = read_checked("fflate.js.gz", entry.sizes.fflate_js_gz)?;
    let fflate_js_br = read_checked("fflate.js.br", entry.sizes.fflate_js_br)?;
    let symbols_json_gz = read_checked("symbols.json.gz", entry.sizes.symbols_json_gz)?;
    let symbols_json_br = read_checked("symbols.json.br", entry.sizes.symbols_json_br)?;

    Ok(Bundles {
        room_html_etag: weak_etag(&room_html),
        room_html,
        room_html_gz,
        room_html_br,
        editor_js_etag: weak_etag(&editor_js),
        editor_js,
        editor_js_gz,
        editor_js_br,
        fflate_js_etag: weak_etag(&fflate_js),
        fflate_js,
        fflate_js_gz,
        fflate_js_br,
        symbols_json_gz,
        symbols_json_br,
        symbols_json_etag: entry.sizes.symbols_json_etag,
    })
}

fn store_in_cache(cache_dir: &Path, key: &str, bundles: &Bundles) -> Result<()> {
    let nonce: u32 = rand::random();
    let temp_dir = cache_dir.join(format!(".tmp-{}-{nonce:08x}", std::process::id()));
    fs::create_dir_all(&temp_dir)?;

    let res = (|| -> Result<()> {
        fs::write(temp_dir.join("room.html"), &bundles.room_html)?;
        fs::write(temp_dir.join("room.html.gz"), &bundles.room_html_gz)?;
        fs::write(temp_dir.join("room.html.br"), &bundles.room_html_br)?;
        fs::write(temp_dir.join("edit.js"), &bundles.editor_js)?;
        fs::write(temp_dir.join("edit.js.gz"), &bundles.editor_js_gz)?;
        fs::write(temp_dir.join("edit.js.br"), &bundles.editor_js_br)?;
        fs::write(temp_dir.join("fflate.js"), &bundles.fflate_js)?;
        fs::write(temp_dir.join("fflate.js.gz"), &bundles.fflate_js_gz)?;
        fs::write(temp_dir.join("fflate.js.br"), &bundles.fflate_js_br)?;
        fs::write(temp_dir.join("symbols.json.gz"), &bundles.symbols_json_gz)?;
        fs::write(temp_dir.join("symbols.json.br"), &bundles.symbols_json_br)?;

        let entry = CacheEntry {
            format: CACHE_FORMAT,
            key: key.to_string(),
            sizes: CacheSizes {
                room_html: bundles.room_html.len(),
                room_html_gz: bundles.room_html_gz.len(),
                room_html_br: bundles.room_html_br.len(),
                editor_js: bundles.editor_js.len(),
                editor_js_gz: bundles.editor_js_gz.len(),
                editor_js_br: bundles.editor_js_br.len(),
                fflate_js: bundles.fflate_js.len(),
                fflate_js_gz: bundles.fflate_js_gz.len(),
                fflate_js_br: bundles.fflate_js_br.len(),
                symbols_json_gz: bundles.symbols_json_gz.len(),
                symbols_json_br: bundles.symbols_json_br.len(),
                symbols_json_etag: bundles.symbols_json_etag.clone(),
            },
        };
        fs::write(temp_dir.join("entry.json"), serde_json::to_vec(&entry)?)?;

        let target = cache_dir.join(key);
        if target.exists() && load_from_cache(&target, key).is_err() {
            fs::remove_dir_all(&target)?;
        }
        fs::rename(&temp_dir, &target)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_dir_all(&temp_dir);
        if cache_dir.join(key).exists() {
            return Ok(());
        }
    }
    res
}

fn prune_cache(cache_dir: &Path) -> Result<()> {
    let mut entries: Vec<(String, SystemTime)> = Vec::new();
    let an_hour_ago = SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    for item in fs::read_dir(cache_dir)?.flatten() {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        let modified = item
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);

        if name.starts_with(".tmp-") {
            if modified < an_hour_ago {
                let _ = fs::remove_dir_all(item.path());
            }
        } else if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            entries.push((name, modified));
        }
    }

    entries.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (name, _) in entries.into_iter().skip(CACHE_ENTRIES) {
        let _ = fs::remove_dir_all(cache_dir.join(name));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_imports_and_exports_for_client_bundle() {
        let src = "import { a } from './a.js';\nexport { b };\nexport function foo() {}\nexport class Bar {}\nexport const x = 1;\n";
        let no_imports = remove_import_statements(src);
        assert!(!no_imports.contains("import "));
        let stripped = remove_export_statements(&no_imports);
        assert!(!stripped.contains("export "));
        assert!(stripped.contains("function foo() {}"));
        assert!(stripped.contains("class Bar {}"));
        assert!(stripped.contains("const x = 1;"));
    }

    #[test]
    fn strips_css_comments_without_touching_strings() {
        let css = r#"/* top */
#roomArea { content: "/* keep */"; /* drop */ color: red; }
/* trailing"#;
        let stripped = strip_css_comments(css);
        assert!(!stripped.contains("top"));
        assert!(!stripped.contains("drop"));
        assert!(!stripped.contains("trailing"));
        assert!(stripped.contains(r#"content: "/* keep */""#));
        assert!(stripped.contains("color: red;"));
    }
}
