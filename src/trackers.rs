use crate::tmdb::Title;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Safe to persist in SQLite. Never store personalized URLs or raw descriptions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub tracker: String,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub category: Option<u32>,
    pub implied_resolution: Option<u16>,
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub freeleech_percent: u8,
    #[serde(default)]
    pub audio_it: bool,
    #[serde(default)]
    pub audio_en: bool,
}

impl Release {
    pub fn matches(&self, t: &Title) -> bool {
        self.tracker == "shareisland"
            && self.id.starts_with("shareisland:")
            && self
                .category
                .is_some_and(|id| crate::shareisland::categories(t.kind).contains(&id))
            && self.tmdb_id.is_none_or(|id| id == t.tmdb_id)
    }
}

pub struct SearchResult {
    pub releases: Vec<Release>,
    pub report: Vec<Value>,
}
