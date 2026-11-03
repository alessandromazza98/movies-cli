use crate::{
    config::Config,
    error::{Error, Result},
    http,
    release::norm,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const BASE: &str = "https://api.themoviedb.org/3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Tv,
}
impl Kind {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_lowercase().as_str() {
            "movie" | "film" => Ok(Self::Movie),
            "tv" | "series" | "serie" | "show" => Ok(Self::Tv),
            _ => Err(Error::invalid("kind must be movie or tv")),
        }
    }
    fn path(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Season {
    pub number: u16,
    pub episodes: u16,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Title {
    /// Stable identity used everywhere: tmdb:movie:98, tmdb:tv:1396.
    pub id: String,
    pub kind: Kind,
    pub tmdb_id: u64,
    pub title: String,
    pub original_title: String,
    pub year: Option<u16>,
    pub overview: String,
    pub popularity: f64,
    /// TV only, regular seasons (specials excluded), filled by details().
    pub seasons: Vec<Season>,
    /// TV only: year of the last aired episode, filled by details().
    #[serde(default)]
    pub end_year: Option<u16>,
}

pub fn parse_id(id: &str) -> Result<(Kind, u64)> {
    let mut parts = id.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("tmdb"), Some(k), Some(n), None) if !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit()) => {
            Ok((Kind::parse(k)?, n.parse().map_err(|_| Error::invalid("Invalid title ID"))?))
        }
        _ => Err(Error::invalid("Title IDs look like tmdb:movie:98 or tmdb:tv:1396")),
    }
}

fn get(c: &Config, path: &str, query: &[(&str, &str)]) -> Result<Value> {
    let client = http::client(10)?;
    http::retry(3, || {
        let r = http::send(
            client
                .get(format!("{BASE}{path}"))
                .bearer_auth(&c.tmdb.token)
                .query(query)
                .query(&[("language", c.tmdb.language.as_str())]),
            "TMDB",
        )?;
        let b = http::body(r, 2 * 1024 * 1024, "TMDB")?;
        serde_json::from_slice(&b).map_err(|_| Error::upstream("TMDB returned invalid JSON"))
    })
}
fn text(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().chars().take(500).collect()
}
fn year(v: &Value) -> Option<u16> {
    let d = v["release_date"].as_str().or(v["first_air_date"].as_str())?;
    d.get(..4)?.parse().ok()
}
fn from_value(v: &Value, kind: Kind) -> Option<Title> {
    let tmdb_id = v["id"].as_u64()?;
    let (t, o) = match kind {
        Kind::Movie => (text(v, "title"), text(v, "original_title")),
        Kind::Tv => (text(v, "name"), text(v, "original_name")),
    };
    if t.is_empty() {
        return None;
    }
    Some(Title {
        id: format!("tmdb:{}:{tmdb_id}", kind.path()),
        kind,
        tmdb_id,
        original_title: if o.is_empty() { t.clone() } else { o },
        title: t,
        year: year(v),
        overview: text(v, "overview").chars().take(240).collect(),
        popularity: v["popularity"].as_f64().unwrap_or(0.),
        seasons: Vec::new(),
        end_year: v["last_air_date"].as_str().and_then(|d| d.get(..4)?.parse().ok()),
    })
}

pub fn search(c: &Config, query: &str, kind: Option<Kind>, year: Option<u16>) -> Result<Vec<Title>> {
    let q = query.trim();
    if q.is_empty() || q.len() > 200 {
        return Err(Error::invalid("Search query must contain 1–200 bytes"));
    }
    let y = year.map(|y| y.to_string());
    let mut out = Vec::new();
    let kinds = kind.map_or(vec![Kind::Movie, Kind::Tv], |k| vec![k]);
    for k in kinds {
        let mut params = vec![("query", q), ("include_adult", "false")];
        if let Some(y) = &y {
            params.push((if k == Kind::Movie { "primary_release_year" } else { "first_air_date_year" }, y));
        }
        let v = get(c, &format!("/search/{}", k.path()), &params)?;
        let results = v["results"]
            .as_array()
            .ok_or_else(|| Error::upstream("TMDB search results are missing"))?;
        out.extend(results.iter().take(10).filter_map(|r| from_value(r, k)));
    }
    out.sort_by(|a, b| b.popularity.total_cmp(&a.popularity));
    Ok(out)
}

pub fn details(c: &Config, id: &str) -> Result<Title> {
    let (kind, n) = parse_id(id)?;
    let v = get(c, &format!("/{}/{n}", kind.path()), &[]).map_err(|e| {
        if e.code == "invalid_upstream_response" && e.message.contains("404") {
            Error::not_found("Unknown TMDB title ID")
        } else {
            e
        }
    })?;
    let mut t = from_value(&v, kind).ok_or_else(|| Error::upstream("TMDB details are incomplete"))?;
    if kind == Kind::Tv {
        t.seasons = v["seasons"]
            .as_array()
            .ok_or_else(|| Error::upstream("TMDB series has no season list"))?
            .iter()
            .filter_map(|s| {
                Some(Season {
                    number: u16::try_from(s["season_number"].as_u64()?).ok()?,
                    episodes: u16::try_from(s["episode_count"].as_u64()?).ok()?,
                })
            })
            .filter(|s| s.number > 0 && s.episodes > 0)
            .collect();
        if t.seasons.is_empty() {
            return Err(Error::not_found("TMDB lists no regular seasons for this series"));
        }
    }
    Ok(t)
}

/// Pick a title only when it is unambiguous: a single exact-name match, or
/// an exact match at least three times as popular as the next exact one.
pub fn resolve(results: &[Title], query: &str) -> Option<usize> {
    let q = norm(query);
    let exact: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, t)| norm(&t.title) == q || norm(&t.original_title) == q)
        .map(|(i, _)| i)
        .collect();
    match exact.as_slice() {
        [] if results.len() == 1 => Some(0),
        [] => None,
        [one] => Some(*one),
        [a, b, ..] => (results[*a].popularity >= 3. * results[*b].popularity.max(0.1)).then_some(*a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(id: u64, title: &str, original: &str, pop: f64) -> Title {
        Title {
            id: format!("tmdb:movie:{id}"),
            kind: Kind::Movie,
            tmdb_id: id,
            title: title.into(),
            original_title: original.into(),
            year: None,
            overview: String::new(),
            popularity: pop,
            seasons: vec![],
            end_year: None,
        }
    }
    #[test]
    fn resolves_only_unambiguous_titles() {
        let r = [t(1, "Il gladiatore", "Gladiator", 90.), t(2, "Il gladiatore II", "Gladiator II", 80.), t(3, "Il gladiatore", "Il gladiatore", 2.)];
        assert_eq!(resolve(&r, "il gladiatore"), Some(0));
        let r = [t(1, "Fargo", "Fargo", 30.), t(2, "Fargo", "Fargo", 20.)];
        assert_eq!(resolve(&r, "Fargo"), None);
        assert_eq!(resolve(&[t(1, "Gladiator", "Gladiator", 1.)], "gladiatr"), Some(0));
        assert_eq!(resolve(&[], "x"), None);
    }
    #[test]
    fn title_ids_are_strict() {
        assert_eq!(parse_id("tmdb:movie:98").unwrap(), (Kind::Movie, 98));
        assert_eq!(parse_id("tmdb:tv:1396").unwrap(), (Kind::Tv, 1396));
        for bad in ["tmdb:movie:", "tmdb:movie:9x", "imdb:movie:1", "tmdb:movie:1:2", "tmdb:book:1"] {
            assert!(parse_id(bad).is_err(), "{bad}");
        }
    }
}
