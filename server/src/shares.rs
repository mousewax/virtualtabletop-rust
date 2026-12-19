use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use parking_lot::RwLock;

use crate::file_writer::write_file_atomic;

/// Thread-safe store for `save/shares.json` (`"/s/<id>" -> "/dl/<room>/<state>"`).
pub struct SharedLinks {
    path: PathBuf,
    links: RwLock<HashMap<String, String>>,
}

impl SharedLinks {
    pub fn load(save_dir: &Path) -> Self {
        let path = save_dir.join("shares.json");
        let links = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            links: RwLock::new(links),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.links.read().get(key).cloned()
    }

    pub fn find_by_target(&self, target: &str) -> Option<String> {
        self.links
            .read()
            .iter()
            .find_map(|(k, v)| (v == target).then(|| k.clone()))
    }

    pub fn insert_and_persist(&self, key: String, target: String) -> std::io::Result<()> {
        let bytes = {
            let mut guard = self.links.write();
            guard.insert(key, target);
            serde_json::to_vec(&*guard).map_err(std::io::Error::other)?
        };
        write_file_atomic(&self.path, &bytes)
    }
}
