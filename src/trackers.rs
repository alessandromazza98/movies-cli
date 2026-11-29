use crate::{config::Config, error::Result, icb};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One tracker listing. `name` is untrusted text used only for parsing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub tracker: String,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub leechers: u64,
    /// Lowercase v1 info hash when the tracker publishes it.
    pub info_hash: Option<String>,
    /// Absolute URL on the tracker's own origin ("" for magnet-only rows).
    pub download_url: String,
    /// Rebuilt magnet (info hash, name, validated trackers) for rows that
    /// only link public torrents; metadata then comes from the swarm.
    #[serde(default)]
    pub magnet: Option<String>,
    pub category: Option<u32>,
    /// Resolution implied by the tracker category (e.g. "Movie UHD").
    pub implied_resolution: Option<u16>,
}

pub struct SearchResult {
    pub releases: Vec<Release>,
    pub report: Vec<Value>,
}

/// Query every configured tracker with each name. A tracker failure is an
/// error, never an empty result: the caller must not mistake an outage for
/// "nothing available".
pub fn search(c: &Config, queries: &[String]) -> Result<SearchResult> {
    let mut releases: Vec<Release> = Vec::new();
    let mut report = Vec::new();
    for q in queries {
        let page = icb::search(c, q)?;
        report.push(json!({"tracker":"icb","query":q,"results":page.releases.len(),"truncated":page.truncated}));
        for r in page.releases {
            if !releases.iter().any(|x| x.id == r.id) {
                releases.push(r);
            }
        }
    }
    Ok(SearchResult { releases, report })
}

pub fn torrent(c: &Config, r: &Release) -> Result<Vec<u8>> {
    match r.tracker.as_str() {
        "icb" if r.download_url.is_empty() => Err(crate::error::Error::internal("Magnet release has no .torrent download")),
        "icb" => icb::torrent(c, &r.download_url),
        _ => Err(crate::error::Error::invalid("Unknown tracker for release")),
    }
}

/// Free-text description of a listing (uploader notes, MediaInfo).
pub fn description(c: &Config, r: &Release) -> Result<String> {
    match r.tracker.as_str() {
        "icb" => icb::description(c, r.id.strip_prefix("icb:").unwrap_or_default()),
        _ => Err(crate::error::Error::invalid("Unknown tracker for release")),
    }
}
