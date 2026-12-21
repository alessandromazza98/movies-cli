//! Share Island's UNIT3D API. Personalized links live only for one worker call.
use crate::{
    config::Config,
    error::{Error, Result},
    http, release,
    tmdb::{Kind, Title},
    trackers::{Release, SearchResult},
};
use reqwest::{Url, blocking::Client};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

const API: &str = "https://shareisland.org/api/torrents";
const MAX_PAGES: usize = 4;

#[derive(Deserialize)]
struct Page {
    data: Vec<Listing>,
    links: Links,
}
#[derive(Deserialize)]
struct Links {
    next: Option<String>,
}
#[derive(Deserialize)]
struct Listing {
    id: String,
    attributes: Attributes,
}
#[derive(Deserialize)]
struct Attributes {
    name: String,
    size: u64,
    seeders: u64,
    leechers: u64,
    category_id: u32,
    tmdb_id: Option<u64>,
    resolution: Option<String>,
    freeleech: Option<String>,
    featured: Option<bool>,
    media_info: Option<String>,
    description: Option<String>,
    download_link: Option<String>,
}

fn invalid() -> Error {
    Error::upstream("Invalid Share Island listing or response")
}

fn valid_id(id: &str) -> bool {
    id.parse::<u64>()
        .is_ok_and(|n| n > 0 && n.to_string() == id)
}

pub(crate) fn categories(kind: Kind) -> &'static [u32] {
    match kind {
        Kind::Movie => &[1, 28],
        Kind::Tv => &[2],
    }
}

impl Listing {
    fn release(self) -> Result<Release> {
        let a = self.attributes;
        if !valid_id(&self.id)
            || a.name.trim().is_empty()
            || a.name.len() > 2048
            || a.name.chars().any(char::is_control)
            || a.size == 0
        {
            return Err(invalid());
        }
        let discount = if a.featured == Some(true) {
            100
        } else {
            a.freeleech
                .as_deref()
                .unwrap_or("0")
                .trim_end_matches('%')
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 100)
                .ok_or_else(invalid)?
        };
        let audio = release::description_languages(&format!(
            "{}\n{}",
            a.media_info.unwrap_or_default(),
            a.description.unwrap_or_default()
        ));
        Ok(Release {
            id: format!("shareisland:{}", self.id),
            tracker: "shareisland".into(),
            name: a.name,
            size_bytes: a.size,
            seeders: a.seeders,
            leechers: a.leechers,
            category: Some(a.category_id),
            tmdb_id: a.tmdb_id.filter(|n| *n > 0),
            implied_resolution: a
                .resolution
                .as_deref()
                .and_then(|s| s.trim_end_matches(['p', 'i']).parse().ok()),
            freeleech_percent: discount,
            audio_it: audio.audio_it,
            audio_en: audio.audio_en,
        })
    }
}

fn api<T: serde::de::DeserializeOwned>(c: &Config, client: &Client, url: Url) -> Result<T> {
    let req = client
        .get(url)
        .bearer_auth(&c.trackers.shareisland.api_token)
        .header("Accept", "application/json");
    let r = http::send(req, "Share Island API")?;
    let b = http::body(r, 16 * 1024 * 1024, "Share Island API")?;
    serde_json::from_slice(&b).map_err(|_| invalid())
}

pub fn search(c: &Config, t: &Title) -> Result<SearchResult> {
    let client = http::client(15)?;
    let mut releases = Vec::new();
    let mut report = Vec::new();
    let mut seen = HashSet::new();
    let mut queries = vec![("tmdbId", t.tmdb_id.to_string())];
    for title in [&t.title, &t.original_title] {
        let name = release::norm(title);
        if !name.is_empty() && !queries.iter().any(|(_, q)| q == &name) {
            queries.push(("name", name));
        }
    }
    // One shared page budget across exact ID and fallback title searches.
    let mut remaining = MAX_PAGES;
    for (field, query) in queries {
        if remaining == 0 {
            break;
        }
        let before = releases.len();
        let mut page = 1;
        let truncated = loop {
            let mut url = Url::parse(&format!("{API}/filter")).map_err(|_| invalid())?;
            url.query_pairs_mut()
                .append_pair(field, &query)
                .append_pair("sortField", "seeders")
                .append_pair("sortDirection", "desc")
                .append_pair("perPage", "50")
                .append_pair("page", &page.to_string());
            for cat in categories(t.kind) {
                url.query_pairs_mut()
                    .append_pair("categories[]", &cat.to_string());
            }
            let p: Page = api(c, &client, url)?;
            if p.data.len() > 50 {
                return Err(invalid());
            }
            remaining -= 1;
            for row in p.data {
                let r = row.release()?;
                if !r.matches(t) || (field == "tmdbId" && r.tmdb_id.is_none()) {
                    continue;
                }
                if seen.insert(r.id.clone()) {
                    releases.push(r);
                }
            }
            // Never follow a server-supplied link with the bearer token.
            if p.links.next.is_none() {
                break false;
            }
            if remaining == 0 {
                break true;
            }
            page += 1;
        };
        report.push(json!({"tracker":"shareisland","field":field,"query":query,"results":releases.len()-before,"truncated":truncated}));
        if field == "tmdbId" && !releases.is_empty() {
            break;
        }
    }
    Ok(SearchResult { releases, report })
}

fn download_url(link: &str) -> Result<Url> {
    let token = link
        .strip_prefix("https://shareisland.org/torrent/download/")
        .ok_or_else(invalid)?;
    if token.len() > 2048
        || !token.split_once('.').is_some_and(|(a, b)| {
            [a, b].iter().all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            })
        })
    {
        return Err(invalid());
    }
    Url::parse(link).map_err(|_| invalid())
}

pub fn torrent(c: &Config, r: &Release) -> Result<Vec<u8>> {
    let id =
        r.id.strip_prefix("shareisland:")
            .filter(|s| valid_id(s))
            .ok_or_else(invalid)?;
    let client = http::client(20)?;
    let mut row: Listing = api(
        c,
        &client,
        Url::parse(&format!("{API}/{id}")).map_err(|_| invalid())?,
    )?;
    let link = row.attributes.download_link.take().ok_or_else(invalid)?;
    let fresh = row.release()?;
    if fresh.id != r.id
        || fresh.category != r.category
        || fresh.tmdb_id != r.tmdb_id
        || fresh.size_bytes != r.size_bytes
        || fresh.name != r.name
    {
        return Err(Error::conflict(
            "Share Island listing changed. Refresh releases before selecting again",
        ));
    }
    let response = http::send(client.get(download_url(&link)?), "Share Island torrent")?;
    http::body(response, 8 * 1024 * 1024, "Share Island torrent")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_keeps_audio_and_discount_but_never_personalized_links() {
        let listing = json!({"id":"42","attributes":{
            "name":"Test 2024 ITA","size":12345,"seeders":5,"leechers":0,
            "tmdb_id":98,"category_id":1,"resolution":"2160p","freeleech":"25%",
            "media_info":"Audio #1\nLanguage : Italian\nText #1\nLanguage : English",
            "download_link":"https://shareisland.org/torrent/download/42.secret",
            "description":"private text"
        }});
        let r = serde_json::from_value::<Listing>(listing.clone())
            .unwrap()
            .release()
            .unwrap();
        assert_eq!(r.id, "shareisland:42");
        assert_eq!(r.implied_resolution, Some(2160));
        assert_eq!(r.freeleech_percent, 25);
        assert!(r.audio_it && !r.audio_en);
        let saved = serde_json::to_string(&r).unwrap();
        assert!(!saved.contains("secret") && !saved.contains("private text"));
        let mut bad = listing;
        bad["id"] = json!("../42");
        assert!(
            serde_json::from_value::<Listing>(bad)
                .unwrap()
                .release()
                .is_err()
        );
        assert!(serde_json::from_value::<Page>(json!({"error":"denied"})).is_err());
    }
    #[test]
    fn download_link_is_confined_to_share_island() {
        assert!(download_url("https://shareisland.org/torrent/download/42.example").is_ok());
        for v in [
            "http://shareisland.org/torrent/download/42.x",
            "https://shareisland.org.evil/torrent/download/42.x",
            "https://shareisland.org/torrent/download/../x",
            "https://shareisland.org/torrent/download/42.x?bad",
            "https://shareisland.org/torrent/download/42.x%2fother",
        ] {
            assert!(download_url(v).is_err());
        }
    }
}
