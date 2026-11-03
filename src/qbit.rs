use crate::{
    config::Config,
    error::{Error, Result},
    http,
};
use reqwest::blocking::{Client, Response};
use serde_json::Value;

pub struct Qb<'a> {
    http: Client,
    c: &'a Config,
}
fn url(c: &Config, endpoint: &str) -> String {
    format!("{}/api/v2/{endpoint}", c.qbittorrent.url.trim_end_matches('/'))
}
/// qBittorrent acknowledges writes with "Ok." or an empty 200/204 body.
fn ack(r: Response, op: &str) -> Result<()> {
    let status = r.status();
    let b = http::body(r, 4096, op)?;
    if (status.is_success() && (b.is_empty() || b == b"Ok.")) || status == reqwest::StatusCode::NO_CONTENT {
        Ok(())
    } else {
        Err(Error::dependency(op))
    }
}
impl<'a> Qb<'a> {
    pub fn connect(c: &'a Config) -> Result<Self> {
        let http = http::builder(15)
            .cookie_store(true)
            .build()
            .map_err(|_| Error::internal("HTTP client initialization failed"))?;
        let r = http::send(
            http.post(url(c, "auth/login"))
                .header("Referer", c.qbittorrent.url.trim_end_matches('/'))
                .form(&[("username", &c.qbittorrent.username), ("password", &c.qbittorrent.password)]),
            "qBittorrent login",
        )?;
        let status = r.status();
        let b = http::body(r, 1024, "qBittorrent login")?;
        if !(status.is_success() && (b.is_empty() || b == b"Ok.")) {
            return Err(Error::new("dependency_auth_failed", "qBittorrent rejected the configured credentials", 4));
        }
        Ok(Self { http, c })
    }
    pub fn get(&self, endpoint: &str, query: &[(&str, &str)]) -> Result<Value> {
        let r = http::send(self.http.get(url(self.c, endpoint)).query(query), endpoint)?;
        serde_json::from_slice(&http::body(r, 8 * 1024 * 1024, endpoint)?)
            .map_err(|_| Error::upstream(format!("qBittorrent {endpoint} returned invalid JSON")))
    }
    fn post(&self, endpoint: &str, form: &[(&str, &str)]) -> Result<()> {
        ack(http::send(self.http.post(url(self.c, endpoint)).form(form), endpoint)?, endpoint)
    }
    /// Ensure the isolated category exists with the expected save path.
    pub fn category(&self, create: bool) -> Result<()> {
        let cats = self.get("torrents/categories", &[])?;
        let q = &self.c.qbittorrent;
        let remote = q.remote_dir.to_string_lossy();
        match cats.get(&q.category) {
            Some(cat) if cat["savePath"].as_str() == Some(remote.as_ref()) => Ok(()),
            Some(_) => Err(Error::conflict("Existing movies-cli category has a different save path")),
            None if create => self.post("torrents/createCategory", &[("category", &q.category), ("savePath", &remote)]),
            None => Err(Error::conflict("Run movies check --create-category to create the isolated category")),
        }
    }
    pub fn info(&self, hash: &str) -> Result<Option<Value>> {
        let v = self.get("torrents/info", &[("hashes", hash)])?;
        let a = v.as_array().ok_or_else(|| Error::upstream("qBittorrent torrent list must be an array"))?;
        if a.len() > 1 {
            return Err(Error::upstream("qBittorrent hash lookup returned multiple torrents"));
        }
        Ok(a.first().cloned())
    }
    /// Torrents of this category that still need bytes.
    pub fn pending_bytes(&self, except: &str) -> Result<u64> {
        let v = self.get("torrents/info", &[("category", &self.c.qbittorrent.category)])?;
        Ok(v.as_array()
            .ok_or_else(|| Error::upstream("qBittorrent torrent list must be an array"))?
            .iter()
            .filter(|t| t["hash"].as_str() != Some(except))
            .filter_map(|t| t["amount_left"].as_u64())
            .sum())
    }
    pub fn owned(&self, v: &Value, job_id: &str) -> Result<()> {
        let expected = self.c.remote_job_dir(job_id);
        if v["category"].as_str() != Some(&self.c.qbittorrent.category)
            || v["save_path"].as_str().map(|p| std::path::Path::new(p.trim_end_matches('/'))) != Some(expected.as_path())
        {
            return Err(Error::new(
                "existing_workflow",
                "This torrent is already in qBittorrent outside this job; it was left untouched",
                5,
            ));
        }
        Ok(())
    }
    /// Add stopped, so unwanted files can be deselected before any download.
    pub fn add_stopped(&self, data: Vec<u8>, job_id: &str) -> Result<()> {
        let q = &self.c.qbittorrent;
        let form = reqwest::blocking::multipart::Form::new()
            .part("torrents", reqwest::blocking::multipart::Part::bytes(data).file_name("release.torrent"))
            .text("category", q.category.clone())
            .text("savepath", self.c.remote_job_dir(job_id).to_string_lossy().to_string())
            .text("autoTMM", "false")
            .text("stopped", "true")
            .text("paused", "true")
            .text("contentLayout", "Original")
            .text("ratioLimit", "-2")
            .text("seedingTimeLimit", "-2") // Inherit the global 14-day limit.
            .text("inactiveSeedingTimeLimit", "-2");
        let r = http::send(self.http.post(url(self.c, "torrents/add")).multipart(form), "qBittorrent torrent add")?;
        let status = r.status();
        let b = http::body(r, 4096, "qBittorrent torrent add")?;
        if status.is_success() && (b.is_empty() || b == b"Ok.") {
            return Ok(());
        }
        // Newer Web API versions answer with a JSON summary.
        if let (true, Ok(v)) = (status.is_success(), serde_json::from_slice::<Value>(&b))
            && v["failure_count"] == 0
            && (v["success_count"] == 1 || v["pending_count"] == 1)
        {
            return Ok(());
        }
        Err(Error::dependency("qBittorrent torrent add; the next tick reconciles by info hash"))
    }
    /// Add a magnet that stops as soon as metadata arrives, so files can be
    /// deselected before any payload is downloaded.
    pub fn add_magnet(&self, magnet: &str, job_id: &str) -> Result<()> {
        if !magnet.starts_with("magnet:?xt=urn:btih:") || magnet.len() > 8192 {
            return Err(Error::invalid("Invalid magnet URI"));
        }
        let q = &self.c.qbittorrent;
        let savepath = self.c.remote_job_dir(job_id).to_string_lossy().to_string();
        self.post(
            "torrents/add",
            &[
                ("urls", magnet),
                ("category", &q.category),
                ("savepath", &savepath),
                ("autoTMM", "false"),
                ("stopped", "false"),
                ("stopCondition", "MetadataReceived"),
                ("contentLayout", "Original"),
                ("ratioLimit", "-2"),
                ("seedingTimeLimit", "-2"),
                ("inactiveSeedingTimeLimit", "-2"),
            ],
        )
    }
    /// The .torrent qBittorrent built from magnet metadata.
    pub fn export(&self, hash: &str) -> Result<Vec<u8>> {
        let r = http::send(self.http.get(url(self.c, "torrents/export")).query(&[("hash", hash)]), "qBittorrent export")?;
        http::body(r, 8 * 1024 * 1024, "qBittorrent export")
    }
    pub fn files(&self, hash: &str) -> Result<Vec<Value>> {
        let v = self.get("torrents/files", &[("hash", hash)])?;
        v.as_array().cloned().ok_or_else(|| Error::upstream("qBittorrent file list must be an array"))
    }
    /// Set the priority (0 = skip, 1 = normal) of files by qBittorrent index.
    pub fn priority(&self, hash: &str, indexes: &[u64], priority: u8) -> Result<()> {
        for chunk in indexes.chunks(200) {
            let ids = chunk.iter().map(u64::to_string).collect::<Vec<_>>().join("|");
            self.post("torrents/filePrio", &[("hash", hash), ("id", &ids), ("priority", &priority.to_string())])?;
        }
        Ok(())
    }
    pub fn start(&self, hash: &str) -> Result<()> {
        match self.post("torrents/start", &[("hashes", hash)]) {
            // Web API v2.11+ (qBittorrent 5) renamed resume to start.
            Err(e) if e.message.ends_with("HTTP 404") => self.post("torrents/resume", &[("hashes", hash)]),
            r => r,
        }
    }
    pub fn reannounce(&self, hash: &str) -> Result<()> {
        self.post("torrents/reannounce", &[("hashes", hash)])
    }
    pub fn delete_with_files(&self, hash: &str) -> Result<()> {
        self.post("torrents/delete", &[("hashes", hash), ("deleteFiles", "true")])
    }
}
