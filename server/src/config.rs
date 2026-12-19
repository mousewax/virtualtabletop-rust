use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use parking_lot::RwLock;
use regex::Regex;
use serde_json::{Map, Value};

use crate::file_writer::copy_file_atomic;

/// Allowlisted keys exposed inside `room.html` (`const config = ...;`),
/// matching `clientConfigKeys` in `server/config.mjs`.
pub const CLIENT_CONFIG_KEYS: &[&str] = &[
    "allowPublicLibraryEdits",
    "betaServers",
    "customTab",
    "libraries",
    "roomNamesCaseSensitive",
    "serverName",
    "urlPrefix",
];

static ASSET_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9_-]+$").expect("valid asset name regex"));

pub struct Config {
    root: PathBuf,
    values: Map<String, Value>,
    port_override: Option<u16>,
    save_dir_override: Option<PathBuf>,
    port_from_env: bool,
    public_library_assets: RwLock<Option<HashMap<String, PathBuf>>>,
}

impl Config {
    /// Load `config.template.json` + `config.json` from `root`, bootstrapping
    /// `config.json` and `client/css/custom.css` on first start identically to `server/config.mjs`.
    pub fn load(root: PathBuf, cli_port: Option<u16>) -> Result<Self> {
        Self::load_with_save_dir(root, cli_port, None)
    }

    /// Same as [`Self::load`] with an explicit save/assets directory override (useful for tests).
    pub fn load_with_save_dir(
        root: PathBuf,
        cli_port: Option<u16>,
        save_dir_override: Option<PathBuf>,
    ) -> Result<Self> {
        let template_path = root.join("config.template.json");
        let config_path = root.join("config.json");
        if !config_path.exists() {
            copy_file_atomic(&template_path, &config_path)
                .with_context(|| format!("failed to bootstrap {}", config_path.display()))?;
        }

        let mut values: Map<String, Value> = serde_json::from_slice(
            &fs::read(&template_path)
                .with_context(|| format!("failed to read {}", template_path.display()))?,
        )?;
        let user_values: Map<String, Value> = serde_json::from_slice(
            &fs::read(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?,
        )?;
        for (k, v) in user_values {
            values.insert(k, v);
        }

        let custom_css_path = root.join("client/css/custom.css");
        let custom_css_template = root.join("client/css/custom_template.css");
        if !custom_css_path.exists() && custom_css_template.exists() {
            copy_file_atomic(&custom_css_template, &custom_css_path)
                .with_context(|| format!("failed to bootstrap {}", custom_css_path.display()))?;
        }

        let port_from_env = std::env::var_os("PORT").is_some();

        Ok(Self {
            root,
            values,
            port_override: cli_port,
            save_dir_override,
            port_from_env,
            public_library_assets: RwLock::new(None),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a configured directory (`"library"`, `"save"`, `"assets"`), honoring `VTT_SAVE_DIR`.
    pub fn directory(&self, name: &str) -> PathBuf {
        if let Some(ref save_override) = self.save_dir_override {
            if name == "save" {
                return save_override.clone();
            }
            if name == "assets" {
                return save_override.join("assets");
            }
        }
        if let Ok(vtt_save) = std::env::var("VTT_SAVE_DIR") {
            if !vtt_save.is_empty() {
                if name == "save" {
                    return PathBuf::from(vtt_save);
                }
                if name == "assets" {
                    return PathBuf::from(vtt_save).join("assets");
                }
            }
        }

        let raw = self
            .values
            .get("directories")
            .and_then(Value::as_object)
            .and_then(|dirs| dirs.get(name))
            .and_then(Value::as_str)
            .unwrap_or(name);

        if raw.starts_with('/') {
            PathBuf::from(raw)
        } else {
            self.root.join(raw)
        }
    }

    /// Retrieve a config entry, checking `ENV_VAR` (`key.to_ascii_uppercase()`) first
    /// to match `Config.get()` in `server/config.mjs`.
    pub fn get(&self, key: &str) -> Value {
        let env_name = key.to_ascii_uppercase();
        if let Ok(val) = std::env::var(&env_name) {
            // PARITY: Node returns raw env string verbatim.
            return Value::String(val);
        }
        self.values.get(key).cloned().unwrap_or(Value::Null)
    }

    pub fn get_str(&self, key: &str) -> String {
        match self.get(key) {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => other.to_string(),
        }
    }

    pub fn get_bool(&self, key: &str) -> bool {
        match self.get(key) {
            Value::Bool(b) => b,
            Value::String(s) => {
                let lower = s.to_ascii_lowercase();
                !lower.is_empty() && !matches!(lower.as_str(), "false" | "0" | "no" | "off")
            }
            Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
            _ => false,
        }
    }

    pub fn get_bool_strict_js(&self, key: &str) -> bool {
        // PARITY: In Node, `if (!Config.get('flag'))` treats non-empty strings (even "false") as truthy.
        // Used for minifyJavascript via explicit check, while roomNamesCaseSensitive / allowPublicLibraryEdits use JS truthiness.
        match self.get(key) {
            Value::Bool(b) => b,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
            Value::Null => false,
            _ => true,
        }
    }

    pub fn port(&self) -> u16 {
        if let Some(p) = self.port_override {
            return p;
        }
        if let Ok(env_port) = std::env::var("PORT") {
            if let Ok(p) = env_port.parse::<u16>() {
                return p;
            }
        }
        self.values
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(8272)
    }

    pub fn port_source_label(&self) -> &'static str {
        if self.port_override.is_some() {
            "the --port CLI flag"
        } else if self.port_from_env {
            "the PORT environment variable"
        } else {
            "\"port\" in config.json"
        }
    }

    pub fn url_prefix(&self) -> String {
        let prefix = self.get_str("urlPrefix");
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() {
            String::new()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        }
    }

    pub fn admin_url(&self) -> Option<String> {
        match self.get("adminURL") {
            Value::String(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    }

    /// Configured `libraries` map (`display label -> folder name`), preserving order.
    pub fn libraries(&self) -> Vec<(String, String)> {
        self.values
            .get("libraries")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Build the allowlisted client config object embedded in `room.html`.
    pub fn client_config(&self) -> Value {
        let mut map = Map::new();
        for &key in CLIENT_CONFIG_KEYS {
            map.insert(key.to_string(), self.get(key));
        }
        Value::Object(map)
    }

    /// Ensure runtime save/assets directories exist identically to `server.mjs`.
    pub fn ensure_directories(&self) -> Result<()> {
        let save = self.directory("save");
        let assets = self.directory("assets");
        fs::create_dir_all(&assets)?;
        fs::create_dir_all(save.join("rooms"))?;
        fs::create_dir_all(save.join("states"))?;
        fs::create_dir_all(save.join("links"))?;
        fs::create_dir_all(save.join("errors"))?;
        Ok(())
    }

    pub fn is_valid_asset_name(asset: &str) -> bool {
        ASSET_NAME_RE.is_match(asset)
    }

    pub fn invalidate_public_library_assets(&self) {
        *self.public_library_assets.write() = None;
    }

    /// Resolve a content-addressed asset name: checks public library assets first,
    /// then `save/assets/<asset>`. Matches `Config.resolveAsset()` in `server/config.mjs`.
    pub fn resolve_asset(&self, asset: &str) -> Option<PathBuf> {
        if !Self::is_valid_asset_name(asset) {
            return None;
        }

        // Populate cache lazily on first lookup.
        let lib_hit = {
            let guard = self.public_library_assets.read();
            if let Some(map) = guard.as_ref() {
                map.get(asset).cloned()
            } else {
                drop(guard);
                let mut write_guard = self.public_library_assets.write();
                let map = write_guard.get_or_insert_with(|| self.scan_public_library_assets());
                map.get(asset).cloned()
            }
        };

        if lib_hit.is_some() {
            return lib_hit;
        }

        let path = self.directory("assets").join(asset);
        if path.exists() {
            Some(path)
        } else {
            None
        }
    }

    fn scan_public_library_assets(&self) -> HashMap<String, PathBuf> {
        let mut assets = HashMap::new();
        let lib_root = self.directory("library");
        for (_, category) in self.libraries() {
            let cat_dir = lib_root.join(category);
            let Ok(game_entries) = fs::read_dir(&cat_dir) else {
                continue;
            };
            for game_entry in game_entries.flatten() {
                let assets_dir = game_entry.path().join("assets");
                let Ok(files) = fs::read_dir(&assets_dir) else {
                    continue;
                };
                for file in files.flatten() {
                    if let Ok(name) = file.file_name().into_string() {
                        assets.insert(name, file.path());
                    }
                }
            }
        }
        assets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_contains_only_allowlisted_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("client/css")).expect("mkdir");
        fs::write(
            dir.path().join("config.template.json"),
            fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../config.template.json"
            ))
            .expect("read template"),
        )
        .expect("write template");
        fs::write(
            dir.path().join("client/css/custom_template.css"),
            "/* custom */\n",
        )
        .expect("write custom template");

        let cfg = Config::load(dir.path().to_path_buf(), None).expect("load");
        assert!(dir.path().join("config.json").exists());
        assert!(dir.path().join("client/css/custom.css").exists());

        let client = cfg.client_config();
        let obj = client.as_object().expect("object");
        assert_eq!(obj.len(), CLIENT_CONFIG_KEYS.len());
        for forbidden in ["adminURL", "directories", "legacyServers", "port"] {
            assert!(!obj.contains_key(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn asset_name_validation_blocks_path_traversal() {
        assert!(Config::is_valid_asset_name("-123456_789"));
        assert!(Config::is_valid_asset_name("42_10"));
        assert!(!Config::is_valid_asset_name("../secret"));
        assert!(!Config::is_valid_asset_name("abc_123"));
        assert!(!Config::is_valid_asset_name(""));
    }
}
