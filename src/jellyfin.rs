use crate::{
    config::Config,
    error::{Error, Result},
    http,
    tmdb::Kind,
};
use serde_json::Value;

fn auth(c: &Config) -> String {
    format!(
        r#"MediaBrowser Client="movies-cli", Device="server", DeviceId="movies-cli", Version="{}", Token="{}""#,
        env!("CARGO_PKG_VERSION"),
        c.jellyfin.api_key
    )
}
fn base(c: &Config) -> &str {
    c.jellyfin.url.trim_end_matches('/')
}

pub fn health(c: &Config) -> Result<()> {
    let r = http::send(http::client(5)?.get(format!("{}/health", base(c))), "Jellyfin health")?;
    let b = http::body(r, 1024, "Jellyfin health")?;
    if b == b"Healthy" { Ok(()) } else { Err(Error::dependency("Jellyfin health")) }
}

/// Ask Jellyfin to scan all libraries. Cheap for a small home library.
pub fn refresh(c: &Config) -> Result<()> {
    let r = http::send(
        http::client(15)?.post(format!("{}/Library/Refresh", base(c))).header("Authorization", auth(c)),
        "Jellyfin library refresh",
    )?;
    http::body(r, 4096, "Jellyfin library refresh").map(|_| ())
}

fn items(c: &Config, client: &reqwest::blocking::Client, query: &[(&str, &str)]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    loop {
        let start = out.len().to_string();
        let r = http::send(
            client
                .get(format!("{}/Items", base(c)))
                .header("Authorization", auth(c))
                .query(query)
                .query(&[("fields", "Path"), ("limit", "500"), ("startIndex", start.as_str())]),
            "Jellyfin items",
        )?;
        let v: Value = serde_json::from_slice(&http::body(r, 16 * 1024 * 1024, "Jellyfin items")?)
            .map_err(|_| Error::upstream("Jellyfin returned invalid JSON"))?;
        let page = v["Items"].as_array().ok_or_else(|| Error::upstream("Jellyfin item list is missing"))?;
        let total = v["TotalRecordCount"].as_u64().unwrap_or(0) as usize;
        out.extend(page.iter().cloned());
        if page.is_empty() || out.len() >= total || out.len() >= 20_000 {
            return Ok(out);
        }
    }
}

/// Find the Jellyfin item whose path lives in our `folder` (folder names
/// carry [tmdbid-N], so they are unique). Returns its ID and the file paths
/// Jellyfin indexed under it: the movie file, or every series episode.
pub fn find(c: &Config, kind: Kind, folder: &str) -> Result<Option<(String, Vec<String>)>> {
    let client = http::client(20)?;
    let item_type = if kind == Kind::Movie { "Movie" } else { "Series" };
    let needle = format!("/{folder}");
    let found = items(c, &client, &[("recursive", "true"), ("includeItemTypes", item_type)])?
        .into_iter()
        .find(|i| i["Path"].as_str().is_some_and(|p| p.ends_with(&needle) || p.contains(&format!("{needle}/"))));
    let Some(item) = found else { return Ok(None) };
    let id = item["Id"].as_str().ok_or_else(|| Error::upstream("Jellyfin item has no Id"))?.to_string();
    let paths = if kind == Kind::Movie {
        item["Path"].as_str().map(str::to_string).into_iter().collect()
    } else {
        items(c, &client, &[("parentId", id.as_str()), ("recursive", "true"), ("includeItemTypes", "Episode"), ("isMissing", "false")])?
            .iter()
            .filter_map(|e| e["Path"].as_str().map(str::to_string))
            .collect()
    };
    Ok(Some((id, paths)))
}
