use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::file_writer::write_file_atomic;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatisticsData {
    #[serde(default)]
    pub stars_per_state: HashMap<String, i64>,
    #[serde(default)]
    pub time_per_state: HashMap<String, HashMap<String, u64>>,
}

struct StatisticsState {
    version: u64,
    data: StatisticsData,
}

/// Thread-safe counterpart to `server/statistics.mjs`.
pub struct Statistics {
    path: PathBuf,
    inner: RwLock<StatisticsState>,
}

impl Statistics {
    pub fn load(save_dir: &std::path::Path) -> Self {
        let path = save_dir.join("statistics.json");
        let data = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            inner: RwLock::new(StatisticsState { version: 1, data }),
        }
    }

    pub fn version(&self) -> u64 {
        self.inner.read().version
    }

    fn compute_time_played(data: &StatisticsData, public_library_id: &str) -> u64 {
        data.time_per_state
            .get(public_library_id)
            .map(|counts| {
                counts
                    .iter()
                    .map(|(players, ticks)| players.parse::<u64>().unwrap_or(0) * ticks)
                    .sum()
            })
            .unwrap_or(0)
    }

    /// Toggle star count for `public_library_id` and return `(stars, time_played, new_version)`.
    pub fn toggle_state_star(&self, public_library_id: &str, starred: bool) -> (i64, u64, u64) {
        let mut guard = self.inner.write();
        let stars = {
            let entry = guard
                .data
                .stars_per_state
                .entry(public_library_id.to_string())
                .or_insert(0);
            *entry += if starred { 1 } else { -1 };
            *entry
        };
        let time_played = Self::compute_time_played(&guard.data, public_library_id);
        guard.version += 1;
        (stars, time_played, guard.version)
    }

    pub fn update_time_statistics(&self, public_library_id: &str, player_count: usize) {
        let mut guard = self.inner.write();
        let by_players = guard
            .data
            .time_per_state
            .entry(public_library_id.to_string())
            .or_default();
        *by_players.entry(player_count.to_string()).or_insert(0) += 1;
        guard.version += 1;
    }

    pub fn stars_and_time(&self, public_library_id: &str) -> (i64, u64) {
        let guard = self.inner.read();
        let stars = guard
            .data
            .stars_per_state
            .get(public_library_id)
            .copied()
            .unwrap_or(0);
        let time_played = Self::compute_time_played(&guard.data, public_library_id);
        (stars, time_played)
    }

    /// Return `(version, sparse_map)` where each non-zero entry maps `publicLibrary -> [stars, timePlayed]`.
    pub fn sparse_stats(&self) -> (u64, Map<String, Value>) {
        let guard = self.inner.read();
        let mut out = Map::new();
        let mut keys: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for k in guard.data.stars_per_state.keys() {
            keys.insert(k.as_str());
        }
        for k in guard.data.time_per_state.keys() {
            keys.insert(k.as_str());
        }
        for k in keys {
            let stars = guard.data.stars_per_state.get(k).copied().unwrap_or(0);
            let time_played = Self::compute_time_played(&guard.data, k);
            if stars != 0 || time_played != 0 {
                out.insert(
                    k.to_string(),
                    Value::Array(vec![Value::from(stars), Value::from(time_played)]),
                );
            }
        }
        (guard.version, out)
    }

    pub fn update_data_inside_states(&self, states: &mut Map<String, Value>) {
        let guard = self.inner.read();
        for state in states.values_mut() {
            let Some(obj) = state.as_object_mut() else {
                continue;
            };
            let pl = obj
                .get("publicLibrary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stars = guard.data.stars_per_state.get(pl).copied().unwrap_or(0);
            let time_played = Self::compute_time_played(&guard.data, pl);
            obj.insert("stars".to_string(), Value::from(stars));
            obj.insert("timePlayed".to_string(), Value::from(time_played));
        }
    }

    pub fn write_to_filesystem(&self) -> std::io::Result<()> {
        let bytes = {
            let guard = self.inner.read();
            serde_json::to_vec_pretty(&guard.data).map_err(std::io::Error::other)?
        };
        write_file_atomic(&self.path, &bytes)
    }
}
