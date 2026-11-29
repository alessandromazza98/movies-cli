use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

pub const CATEGORY: &str = "movies-cli";
const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub state_dir: PathBuf,
    pub tmdb: Tmdb,
    pub trackers: Trackers,
    pub qbittorrent: Qbit,
    pub library: Library,
    pub jellyfin: Jellyfin,
    #[serde(default)]
    pub notify: Option<Notify>,
    pub api_token: String,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub policy: Policy,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tmdb {
    /// TMDB "API Read Access Token" (v4 bearer token).
    pub token: String,
    #[serde(default = "default_tmdb_language")]
    pub language: String,
}
fn default_tmdb_language() -> String {
    "it-IT".into()
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trackers {
    pub icb: Option<Icb>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Icb {
    pub base_url: String,
    pub username: String,
    pub password: String,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Qbit {
    pub url: String,
    pub username: String,
    pub password: String,
    pub category: String,
    /// Download directory as qBittorrent sees it (inside its container).
    pub remote_dir: PathBuf,
    /// The same directory as this host sees it.
    pub local_dir: PathBuf,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub movies_dir: PathBuf,
    pub tv_dir: PathBuf,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Jellyfin {
    pub url: String,
    pub api_key: String,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Notify {
    /// Instinct's inbox; receives a short wake-up email per actionable state.
    pub to: String,
    pub smtp: Smtp,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub tls: String,
    pub username: String,
    pub password: String,
    pub from: String,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub client_token: Option<String>,
    pub requests_per_minute: u32,
    pub jobs_per_day: u32,
}
impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            client_token: None,
            requests_per_minute: 30,
            jobs_per_day: 10,
        }
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub min_resolution: u16,
    pub default_language: String,
    pub max_movie_bytes: u64,
    pub max_season_bytes: u64,
    /// Space that must remain free after every planned download completes.
    pub min_free_bytes: u64,
    pub min_seeders: u64,
    pub stall_hours: u64,
    /// UHD Blu-ray remuxes usually carry Dolby Vision profile 7, which the
    /// Google TV Streamer is reported not to play. Off until tested.
    pub allow_dv_profile7: bool,
    pub max_active_jobs: u32,
    /// Releases whose name carries no language evidence get their tracker
    /// description read, for at most this many per search. 0 disables it.
    pub description_checks: u8,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            min_resolution: 1080,
            default_language: "it".into(),
            max_movie_bytes: 100 * GIB,
            max_season_bytes: 300 * GIB,
            min_free_bytes: 100 * GIB,
            min_seeders: 1,
            stall_hours: 12,
            allow_dv_profile7: false,
            max_active_jobs: 10,
            description_checks: 3,
        }
    }
}

fn safe_path(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}
fn origin(url: &str, what: &str, https_only: bool) -> Result<reqwest::Url> {
    let u = reqwest::Url::parse(url).map_err(|_| Error::invalid(format!("Invalid {what} URL")))?;
    let scheme_ok = if https_only {
        u.scheme() == "https"
    } else {
        matches!(u.scheme(), "http" | "https")
    };
    if !scheme_ok
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.host_str().is_none()
        || u.path() != "/"
    {
        return Err(Error::invalid(format!(
            "{what} must be a bare origin such as https://host/"
        )));
    }
    Ok(u)
}
fn filled(v: &str) -> bool {
    !v.trim().is_empty() && !v.starts_with("FILL_ME") && !v.starts_with("SET_BY")
}
pub fn language(input: &str) -> Result<String> {
    match input.trim().to_lowercase().as_str() {
        "it" | "ita" | "italian" | "italiano" => Ok("it".into()),
        "en" | "eng" | "english" | "inglese" => Ok("en".into()),
        _ => Err(Error::invalid("Language must be it or en")),
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let m = fs::metadata(path)?;
        if m.permissions().mode() & 0o077 != 0 {
            return Err(Error::invalid(
                "Config contains secrets and must have mode 0600",
            ));
        }
        let c: Self = serde_json::from_slice(&fs::read(path)?)
            .map_err(|e| Error::invalid(format!("Invalid config JSON: {e}")))?;
        c.validate()?;
        Ok(c)
    }
    pub fn validate(&self) -> Result<()> {
        let q = &self.qbittorrent;
        if q.category != CATEGORY {
            return Err(Error::invalid(
                "qBittorrent category must be movies-cli to isolate this workflow",
            ));
        }
        let paths = [
            &self.state_dir,
            &q.local_dir,
            &q.remote_dir,
            &self.library.movies_dir,
            &self.library.tv_dir,
        ];
        if !paths.iter().all(|p| safe_path(p)) {
            return Err(Error::invalid(
                "Paths must be absolute without parent traversal",
            ));
        }
        for d in [&q.remote_dir, &q.local_dir] {
            if d.file_name().and_then(|s| s.to_str()) != Some(CATEGORY) {
                return Err(Error::invalid("Download paths must end in movies-cli"));
            }
        }
        let local = [
            &self.state_dir,
            &q.local_dir,
            &self.library.movies_dir,
            &self.library.tv_dir,
        ];
        for (i, a) in local.iter().enumerate() {
            for b in local.iter().skip(i + 1) {
                if a.starts_with(b) || b.starts_with(a) {
                    return Err(Error::invalid(
                        "State, download, movie and TV directories must not overlap",
                    ));
                }
            }
        }
        origin(&q.url, "qBittorrent", false)?;
        origin(&self.jellyfin.url, "Jellyfin", false)?;
        if !filled(&self.tmdb.token) || self.tmdb.token.contains(['\r', '\n']) {
            return Err(Error::invalid(
                "Configure tmdb.token with the TMDB API Read Access Token",
            ));
        }
        if !matches!(self.tmdb.language.as_str(), "it-IT" | "en-US") {
            return Err(Error::invalid("tmdb.language must be it-IT or en-US"));
        }
        if !filled(&self.jellyfin.api_key) || !self.jellyfin.api_key.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::invalid("Configure jellyfin.api_key"));
        }
        let Some(icb) = &self.trackers.icb else {
            return Err(Error::invalid("Configure at least one tracker"));
        };
        let u = origin(&icb.base_url, "Il Corsaro Blu", true)?;
        if !matches!(u.host_str(), Some("ilcorsaroblu.org" | "www.ilcorsaroblu.org")) {
            return Err(Error::invalid("Il Corsaro Blu must use its official origin"));
        }
        if !filled(&icb.username) || !filled(&icb.password) {
            return Err(Error::invalid(
                "Configure trackers.icb.username and trackers.icb.password",
            ));
        }
        if let Some(n) = &self.notify {
            if !matches!(n.smtp.tls.as_str(), "starttls" | "tls") || n.smtp.host.is_empty() {
                return Err(Error::invalid("SMTP must use starttls or tls with a host"));
            }
            for a in [&n.smtp.from, &n.to] {
                a.parse::<lettre::message::Mailbox>()
                    .map_err(|_| Error::invalid("Configure valid notification mailboxes"))?;
            }
        }
        if self.api_token.len() < 32 || !self.api_token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::invalid("api_token needs 32+ visible ASCII characters"));
        }
        if self.api.client_token.as_ref().is_some_and(|t| {
            t.len() < 32 || t == &self.api_token || !t.bytes().all(|b| b.is_ascii_graphic())
        }) {
            return Err(Error::invalid(
                "api.client_token must differ from api_token and have 32+ visible ASCII characters",
            ));
        }
        let p = &self.policy;
        if !(1..=600).contains(&self.api.requests_per_minute)
            || !(1..=100).contains(&self.api.jobs_per_day)
            || !matches!(p.min_resolution, 720 | 1080 | 2160)
            || language(&p.default_language).is_err()
            || !(GIB..=2048 * GIB).contains(&p.max_movie_bytes)
            || !(GIB..=4096 * GIB).contains(&p.max_season_bytes)
            || p.min_free_bytes < 10 * GIB
            || !(1..=168).contains(&p.stall_hours)
            || !(1..=50).contains(&p.max_active_jobs)
            || p.description_checks > 10
        {
            return Err(Error::invalid("api or policy values are out of range"));
        }
        Ok(())
    }
    pub fn init_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        fs::set_permissions(&self.state_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    pub fn icb(&self) -> &Icb {
        self.trackers.icb.as_ref().expect("validated")
    }
    pub fn local_job_dir(&self, job_id: &str) -> PathBuf {
        self.qbittorrent.local_dir.join(job_id)
    }
    pub fn remote_job_dir(&self, job_id: &str) -> PathBuf {
        self.qbittorrent.remote_dir.join(job_id)
    }
}

#[cfg(test)]
pub fn test_config(root: &Path) -> Config {
    Config {
        state_dir: root.join("state"),
        tmdb: Tmdb {
            token: "test-token".into(),
            language: "it-IT".into(),
        },
        trackers: Trackers {
            icb: Some(Icb {
                base_url: "https://ilcorsaroblu.org/".into(),
                username: "user".into(),
                password: "pass".into(),
            }),
        },
        qbittorrent: Qbit {
            url: "http://127.0.0.1:1/".into(),
            username: "admin".into(),
            password: "pw".into(),
            category: CATEGORY.into(),
            remote_dir: "/downloads/movies-cli".into(),
            local_dir: root.join("downloads/movies-cli"),
        },
        library: Library {
            movies_dir: root.join("media/movies"),
            tv_dir: root.join("media/tv"),
        },
        jellyfin: Jellyfin {
            url: "http://127.0.0.1:1/".into(),
            api_key: "abcdef0123456789abcdef0123456789".into(),
        },
        notify: None,
        api_token: "owner-token-for-tests-0123456789abcdef".into(),
        api: ApiConfig::default(),
        policy: Policy::default(),
    }
}
