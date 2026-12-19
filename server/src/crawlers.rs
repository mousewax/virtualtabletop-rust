use std::fs;
use std::path::Path;

use fancy_regex::Regex as FancyRegex;
use serde::Deserialize;

#[derive(Deserialize)]
struct CrawlerEntry {
    pattern: String,
}

/// Matches known bot `User-Agent` strings (excluding `HeadlessChrome`),
/// mirroring `createBotPattern()` in `server.mjs`.
pub struct CrawlerMatcher {
    patterns: Vec<FancyRegex>,
}

impl CrawlerMatcher {
    pub fn load(root: &Path) -> Self {
        let path = root.join("node_modules/crawler-user-agents/crawler-user-agents.json");
        let Ok(raw) = fs::read_to_string(path) else {
            return Self {
                patterns: Vec::new(),
            };
        };
        let Ok(entries) = serde_json::from_str::<Vec<CrawlerEntry>>(&raw) else {
            return Self {
                patterns: Vec::new(),
            };
        };

        let patterns = entries
            .into_iter()
            .filter(|e| e.pattern != "HeadlessChrome")
            .filter_map(|e| FancyRegex::new(&e.pattern).ok())
            .collect();

        Self { patterns }
    }

    pub fn is_bot(&self, user_agent: &str) -> bool {
        self.patterns
            .iter()
            .any(|re| re.is_match(user_agent).unwrap_or(false))
    }
}
