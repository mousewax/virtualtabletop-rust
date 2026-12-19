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

/// Thread-safe counterpart to `server/statistics.mjs`.
pub struct Statistics {
    path: PathBuf,
    data: RwLock<StatisticsData>,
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
            data: RwLock::new(data),
        }
    }

    pub fn toggle_state_star(&self, public_library_id: &str, starred: bool) {
        let mut data = self.data.write();
        let entry = data
            .stars_per_state
            .entry(public_library_id.to_string())
            .or_insert(0);
        *entry += if starred { 1 } else { -1 };
    }

    pub fn update_time_statistics(&self, public_library_id: &str, player_count: usize) {
        let mut data = self.data.write();
        let by_players = data
            .time_per_state
            .entry(public_library_id.to_string())
            .or_default();
        *by_players.entry(player_count.to_string()).or_insert(0) += 1;
    }

    pub fn stars_and_time(&self, public_library_id: &str) -> (i64, u64) {
        let data = self.data.read();
        let stars = data
            .stars_per_state
            .get(public_library_id)
            .copied()
            .unwrap_or(0);
        let time_played = data
            .time_per_state
            .get(public_library_id)
            .map(|counts| {
                counts
                    .iter()
                    .map(|(players, ticks)| {
                        let p = players.parse::<u64>().unwrap_or(0);
                        p * ticks
                    })
                    .sum()
            })
            .unwrap_or(0);
        (stars, time_played)
    }

    pub fn update_data_inside_states(&self, states: &mut Map<String, Value>) {
        let data = self.data.read();
        for state in states.values_mut() {
            let Some(obj) = state.as_object_mut() else {
                continue;
            };
            let pl = obj
                .get("publicLibrary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stars = data.stars_per_state.get(pl).copied().unwrap_or(0);
            let time_played: u64 = data
                .time_per_state
                .get(pl)
                .map(|counts| {
                    counts
                        .iter()
                        .map(|(players, ticks)| players.parse::<u64>().unwrap_or(0) * ticks)
                        .sum()
                })
                .unwrap_or(0);
            obj.insert("stars".to_string(), Value::from(stars));
            obj.insert("timePlayed".to_string(), Value::from(time_played));
        }
    }

    pub fn write_to_filesystem(&self) -> std::io::Result<()> {
        let bytes = {
            let data = self.data.read();
            serde_json::to_vec_pretty(&*data).map_err(std::io::Error::other)?
        };
        write_file_atomic(&self.path, &bytes)
    }
}
