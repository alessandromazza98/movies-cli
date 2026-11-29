//! Il Corsaro Blu (XBTIT) adapter: form login, HTML search, .torrent fetch.
//! An expired or rejected session is always an error, never "0 results".
use crate::{
    config::Config,
    error::{Error, Result},
    http,
    trackers::Release,
};
use reqwest::{Url, blocking::Client, cookie::CookieStore};
use scraper::{ElementRef, Html, Selector};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MIN_SPACING: Duration = Duration::from_secs(2);
const LOGIN_BACKOFF_SECS: u64 = 600;
const VIDEO_CATEGORIES: &[u32] = &[11, 13, 14, 15, 17, 19, 20, 21, 24, 25, 28, 29, 35, 36, 38, 39, 46, 50];
/// Categories that can hold 1080p+ video (UHD, 1080p, BDRip, generic film/TV,
/// anime, cartoons, documentaries). 720p/SD/DVD/3D categories are skipped.
const SEARCH_CATEGORIES: &str = "25;13;19;17;39;21;36;50;28;29;35;38;46";
const MAX_PAGES: usize = 4;

static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
/// Polite spacing between requests from this process.
fn pace() {
    let mut last = LAST_REQUEST.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(t) = *last {
        let since = t.elapsed();
        if since < MIN_SPACING {
            std::thread::sleep(MIN_SPACING - since);
        }
    }
    *last = Some(Instant::now());
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub struct Page {
    pub releases: Vec<Release>,
    pub truncated: bool,
}

struct Session {
    http: Client,
    jar: Arc<reqwest::cookie::Jar>,
    base: Url,
}
impl Session {
    fn new(c: &Config) -> Result<Self> {
        let base = Url::parse(&c.icb().base_url).map_err(|_| Error::invalid("Invalid ICB URL"))?;
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let saved = c.state_dir.join("icb-session");
        if let Ok(s) = fs::read_to_string(&saved) {
            for cookie in s.split("; ").filter(|s| s.contains('=')) {
                jar.add_cookie_str(cookie, &base);
            }
        }
        let host = base.host_str().unwrap_or_default().to_string();
        let http = http::builder(20)
            .cookie_provider(jar.clone())
            .redirect(reqwest::redirect::Policy::custom(move |a| {
                if a.previous().len() >= 5 || a.url().host_str() != Some(host.as_str()) {
                    a.stop()
                } else {
                    a.follow()
                }
            }))
            .build()
            .map_err(|_| Error::internal("HTTP client initialization failed"))?;
        Ok(Self { http, jar, base })
    }
    fn url(&self, path: &str) -> Result<Url> {
        self.base.join(path).map_err(|_| Error::internal("Invalid ICB path"))
    }
    fn get(&self, url: Url, limit: u64, op: &str) -> Result<Vec<u8>> {
        pace();
        http::body(http::send(self.http.get(url), op)?, limit, op)
    }
    fn save(&self, c: &Config) -> Result<()> {
        let Some(v) = self.jar.cookies(&self.base) else {
            return Ok(());
        };
        let path = c.state_dir.join("icb-session");
        let tmp = path.with_extension("tmp");
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(v.as_bytes())?;
        f.sync_all()?;
        fs::rename(tmp, path)?;
        Ok(())
    }
    fn login(&self, c: &Config) -> Result<()> {
        let marker = c.state_dir.join("icb-login-failed");
        if let Some(t) = fs::read_to_string(&marker).ok().and_then(|s| s.trim().parse::<u64>().ok())
            && now() < t + LOGIN_BACKOFF_SECS
        {
            return Err(Error::new(
                "tracker_auth_failed",
                "Il Corsaro Blu login failed recently; check trackers.icb credentials (next attempt allowed within 10 minutes)",
                4,
            ));
        }
        let page = self.get(self.url("index.php?page=login")?, 1024 * 1024, "ICB login page")?;
        let mut form: Vec<(String, String)> = hidden_inputs(&String::from_utf8_lossy(&page));
        form.retain(|(k, _)| k != "uid" && k != "pwd");
        form.push(("uid".into(), c.icb().username.clone()));
        form.push(("pwd".into(), c.icb().password.clone()));
        pace();
        let r = http::send(
            self.http.post(self.url("index.php?page=login&returnto=index.php")?).form(&form),
            "ICB login",
        )?;
        let body = String::from_utf8_lossy(&http::body(r, 1024 * 1024, "ICB login")?).into_owned();
        let home = if logged_in(&body) {
            body
        } else {
            String::from_utf8_lossy(&self.get(self.url("index.php")?, 1024 * 1024, "ICB home")?).into_owned()
        };
        if !logged_in(&home) {
            fs::write(&marker, now().to_string())?;
            return Err(Error::new(
                "tracker_auth_failed",
                format!(
                    "Il Corsaro Blu rejected the login{}",
                    login_error(&home).map(|m| format!(": {m}")).unwrap_or_default()
                ),
                4,
            ));
        }
        let _ = fs::remove_file(&marker);
        self.save(c)
    }
    /// GET an authenticated page, logging in once if the session expired.
    fn page(&self, c: &Config, url: Url, op: &str) -> Result<String> {
        let first = String::from_utf8_lossy(&self.get(url.clone(), 4 * 1024 * 1024, op)?).into_owned();
        if logged_in(&first) {
            return Ok(first);
        }
        self.login(c)?;
        let second = String::from_utf8_lossy(&self.get(url, 4 * 1024 * 1024, op)?).into_owned();
        if !logged_in(&second) {
            return Err(Error::new(
                "tracker_auth_expired",
                "Il Corsaro Blu session is not accepted even after a fresh login",
                4,
            ));
        }
        Ok(second)
    }
}

fn logged_in(html: &str) -> bool {
    html.contains("logout.php")
}
fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}
fn hidden_inputs(html: &str) -> Vec<(String, String)> {
    static INPUT: LazyLock<Selector> = LazyLock::new(|| sel(r#"form[name="login"] input"#));
    Html::parse_document(html)
        .select(&INPUT)
        .filter(|e| e.value().attr("type").is_some_and(|t| t.eq_ignore_ascii_case("hidden")))
        .filter_map(|e| Some((e.value().attr("name")?.to_string(), e.value().attr("value").unwrap_or("").to_string())))
        .collect()
}
fn login_error(html: &str) -> Option<String> {
    static ERR: LazyLock<Selector> = LazyLock::new(|| sel(r#"span[style="color:#FF0000;"]"#));
    let t: String = Html::parse_document(html).select(&ERR).next()?.text().collect::<String>();
    let t: String = t.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace() || ".,:;!'-".contains(*c)).take(160).collect();
    (!t.trim().is_empty()).then(|| t.trim().to_string())
}

fn query_param(href: &str, key: &str) -> Option<String> {
    let u = Url::parse("https://x/").ok()?.join(href).ok()?;
    u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}
fn text(e: &ElementRef) -> String {
    e.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}
fn count(s: &str) -> Option<u64> {
    let d: String = s.chars().filter(char::is_ascii_digit).collect();
    if d.is_empty() || d.len() > 9 { None } else { d.parse().ok() }
}
pub fn size(s: &str) -> Option<u64> {
    let s = s.trim().replace('\u{a0}', " ");
    let (n, unit) = s.rsplit_once(' ')?;
    let n = n.trim();
    let n = if n.contains(',') && !n.contains('.') { n.replace(',', ".") } else { n.replace(',', "") };
    let n: f64 = n.parse().ok()?;
    let mult = match unit.to_ascii_uppercase().as_str() {
        "B" => 1f64,
        "KB" | "KIB" => 1024.,
        "MB" | "MIB" => 1024f64.powi(2),
        "GB" | "GIB" => 1024f64.powi(3),
        "TB" | "TIB" => 1024f64.powi(4),
        _ => return None,
    };
    (n.is_finite() && n >= 0. && n * mult < 1e15).then_some((n * mult) as u64)
}
fn base32_hex(s: &str) -> Option<String> {
    let mut bits = 0u64;
    let mut n = 0;
    let mut out = Vec::new();
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        } as u64;
        bits = (bits << 5) | v;
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    (out.len() == 20).then(|| hex::encode(out))
}
/// Rebuild a magnet from its info hash: the site's own tracker list is a
/// mangled PHP-serialized blob, so only well-formed announce URLs found in it
/// are kept. Returns (lowercase hex info hash, magnet URI).
pub fn magnet(href: &str, name: &str) -> Option<(String, String)> {
    static TRACKER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:udp|https?)://[A-Za-z0-9.-]{1,100}(?::\d{1,5})?/announce").unwrap());
    let u = Url::parse(href).ok()?;
    let xt = u.query_pairs().find(|(k, _)| k == "xt")?.1.into_owned();
    let raw = xt.strip_prefix("urn:btih:")?;
    let hash = match raw.len() {
        40 if raw.bytes().all(|b| b.is_ascii_hexdigit()) => raw.to_ascii_lowercase(),
        32 => base32_hex(raw)?,
        _ => return None,
    };
    let mut out = Url::parse(&format!("magnet:?xt=urn:btih:{hash}")).ok()?;
    {
        let mut q = out.query_pairs_mut();
        q.append_pair("dn", name);
        let mut seen = Vec::new();
        for (_, v) in u.query_pairs().filter(|(k, _)| k == "tr") {
            for t in TRACKER.find_iter(&v).map(|m| m.as_str().to_string()) {
                if !seen.contains(&t) && seen.len() < 10 {
                    q.append_pair("tr", &t);
                    seen.push(t);
                }
            }
        }
    }
    Some((hash, out.to_string()))
}
fn implied_resolution(cat: u32) -> Option<u16> {
    match cat {
        25 => Some(2160),
        13 | 19 => Some(1080),
        14 | 20 => Some(720),
        11 | 24 => Some(480),
        _ => None,
    }
}

/// Parse a search results page. Rows are recognised by their category link
/// (as in Jackett's maintained definition); columns are read from the end.
pub fn parse_results(html: &str, base: &Url) -> Result<Page> {
    static ROW: LazyLock<Selector> = LazyLock::new(|| sel("table.lista tr"));
    static A: LazyLock<Selector> = LazyLock::new(|| sel("a[href]"));
    static PAGER: LazyLock<Selector> = LazyLock::new(|| sel(r#"a[href*="pages="]"#));
    let doc = Html::parse_document(html);
    let mut releases = Vec::new();
    let mut malformed = 0;
    for row in doc.select(&ROW) {
        let tds: Vec<ElementRef> = row
            .children()
            .filter_map(ElementRef::wrap)
            .filter(|e| e.value().name() == "td")
            .collect();
        let links: Vec<(String, ElementRef)> = row
            .select(&A)
            .filter_map(|a| Some((a.value().attr("href")?.to_string(), a)))
            .collect();
        let Some(cat) = links
            .iter()
            .find(|(h, _)| h.starts_with("index.php?page=torrents&category="))
            .and_then(|(h, _)| query_param(h, "category"))
            .and_then(|c| c.parse::<u32>().ok())
        else {
            continue;
        };
        if tds.len() < 8 || !VIDEO_CATEGORIES.contains(&cat) {
            continue;
        }
        let Some(title_link) = tds[1].select(&A).next() else {
            malformed += 1;
            continue;
        };
        let name = text(&title_link);
        let download = links.iter().find(|(h, _)| h.starts_with("download.php?id="));
        let magnet_link = links.iter().find(|(h, _)| h.starts_with("magnet:?"));
        let (id, download_url, magnet_uri) = match (download, magnet_link) {
            (Some((dl_href, _)), _) => {
                let id = query_param(dl_href, "id").unwrap_or_default().to_ascii_lowercase();
                let url = base.join(dl_href).map_err(|_| Error::upstream("ICB download link is invalid"))?;
                if url.origin() != base.origin() {
                    malformed += 1;
                    continue;
                }
                (id, url.to_string(), None)
            }
            (None, Some((m, _))) => match magnet(m, &name) {
                Some((hash, uri)) => (hash, String::new(), Some(uri)),
                None => {
                    malformed += 1;
                    continue;
                }
            },
            (None, None) => {
                malformed += 1;
                continue;
            }
        };
        let n = tds.len();
        let (Some(size_bytes), Some(seeders), Some(leechers)) = (size(&text(&tds[n - 2])), count(&text(&tds[n - 6])), count(&text(&tds[n - 5]))) else {
            malformed += 1;
            continue;
        };
        if name.is_empty() || name.len() > 400 || id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            malformed += 1;
            continue;
        }
        let info_hash = (id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.clone());
        releases.push(Release {
            id: format!("icb:{id}"),
            tracker: "icb".into(),
            name,
            size_bytes,
            seeders,
            leechers,
            info_hash,
            download_url,
            magnet: magnet_uri,
            category: Some(cat),
            implied_resolution: implied_resolution(cat),
        });
    }
    if malformed > 0 && releases.is_empty() {
        return Err(Error::upstream(format!(
            "Il Corsaro Blu results page changed shape ({malformed} unreadable rows); the parser needs updating"
        )));
    }
    Ok(Page { truncated: doc.select(&PAGER).next().is_some(), releases })
}

/// Search HD-capable categories, most-seeded first, following up to
/// MAX_PAGES result pages. `truncated` reports results beyond that.
pub fn search(c: &Config, query: &str) -> Result<Page> {
    let s = Session::new(c)?;
    let mut all = Page { releases: Vec::new(), truncated: false };
    for page in 1..=MAX_PAGES {
        let mut url = s.url("index.php")?;
        url.query_pairs_mut()
            .append_pair("page", "torrents")
            .append_pair("search", query)
            .append_pair("category", SEARCH_CATEGORIES)
            .append_pair("options", "0")
            .append_pair("active", "0")
            .append_pair("order", "5")
            .append_pair("by", "2");
        if page > 1 {
            url.query_pairs_mut().append_pair("pages", &page.to_string());
        }
        let p = parse_results(&s.page(c, url, "ICB search")?, &s.base)?;
        let before = all.releases.len();
        for r in p.releases {
            if !all.releases.iter().any(|x| x.id == r.id) {
                all.releases.push(r);
            }
        }
        all.truncated = p.truncated && page == MAX_PAGES;
        if !p.truncated || all.releases.len() == before {
            break;
        }
    }
    Ok(all)
}

/// The "Descrizione" cell of a details page as plain text, one line per
/// <br>. MediaInfo blocks are HTML-escaped twice on ICB, so their line
/// breaks arrive as literal "<br />" text and are split here too.
/// None when the page has no description cell (changed shape).
pub fn parse_description(html: &str) -> Option<String> {
    static TR: LazyLock<Selector> = LazyLock::new(|| sel("tr"));
    const MAX: usize = 512 * 1024;
    let doc = Html::parse_document(html);
    let cell = doc.select(&TR).find_map(|tr| {
        let tds: Vec<ElementRef> = tr.children().filter_map(ElementRef::wrap).filter(|e| e.value().name() == "td").collect();
        (tds.len() >= 2 && matches!(text(&tds[0]).as_str(), "Descrizione" | "Description")).then(|| tds[1])
    })?;
    let mut out = String::new();
    for node in cell.descendants() {
        if out.len() > MAX {
            break;
        }
        match node.value() {
            scraper::Node::Text(t) => out.push_str(t),
            scraper::Node::Element(e) if matches!(e.name(), "br" | "div" | "p" | "tr" | "li") => out.push('\n'),
            _ => {}
        }
    }
    Some(out.replace("<br />", "\n").replace("<br/>", "\n").replace("<br>", "\n"))
}

/// Description text of one listing, for language evidence the name lacks.
pub fn description(c: &Config, id: &str) -> Result<String> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Error::invalid("Invalid ICB release ID"));
    }
    let s = Session::new(c)?;
    let mut url = s.url("index.php")?;
    url.query_pairs_mut().append_pair("page", "torrent-details").append_pair("id", id);
    let html = s.page(c, url, "ICB torrent details")?;
    parse_description(&html).ok_or_else(|| Error::upstream("Il Corsaro Blu details page changed shape (no description); the parser needs updating"))
}

pub fn torrent(c: &Config, download_url: &str) -> Result<Vec<u8>> {
    let s = Session::new(c)?;
    let url = Url::parse(download_url).map_err(|_| Error::invalid("Invalid ICB download URL"))?;
    if url.origin() != s.base.origin() || !url.path().ends_with("/download.php") {
        return Err(Error::invalid("Download URL is not on the Il Corsaro Blu origin"));
    }
    for attempt in 0..2 {
        let b = s.get(url.clone(), 8 * 1024 * 1024, "ICB torrent download")?;
        if b.first() == Some(&b'd') {
            return Ok(b);
        }
        if attempt == 0 && !logged_in(&String::from_utf8_lossy(&b)) {
            s.login(c)?;
            continue;
        }
        break;
    }
    Err(Error::upstream("Il Corsaro Blu did not return a .torrent file"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_a_real_results_page() {
        // A capture of real result rows is kept out of the repository (tracker
        // content); the test runs only where tests/fixtures/private/ has it.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/private/icb-search-real.html");
        let Ok(html) = std::fs::read_to_string(path) else {
            eprintln!("skipping: {path} not present");
            return;
        };
        let page = parse_results(&html, &Url::parse("https://ilcorsaroblu.org/").unwrap()).unwrap();
        for r in &page.releases {
            println!("{} | cat {:?} | {} B | S{} L{} | {}", r.id, r.category, r.size_bytes, r.seeders, r.leechers, r.name);
        }
        // 39 rows from HD categories: .torrent downloads and magnet-only rows.
        assert_eq!(page.releases.len(), 39);
        assert!(page.releases.iter().all(|r| r.info_hash.as_ref().is_some_and(|h| h.len() == 40) && r.size_bytes > 0));
        let magnets = page.releases.iter().filter(|r| r.magnet.is_some()).count();
        assert_eq!(magnets, 31);
        assert!(page.releases.iter().all(|r| r.magnet.is_some() != !r.download_url.is_empty()));
        assert!(page.releases.iter().any(|r| r.implied_resolution == Some(2160)));
        assert!(page.truncated);
    }
    #[test]
    fn rebuilds_magnets_from_mangled_tracker_lists() {
        let tr = "a%3A1%3A%7Bs%3A42%3A%22udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce%22%3Bjunk%22http%3A%2F%2Fevil%22";
        let href = format!("magnet:?xt=urn:btih:7AACEE10F0C74153E90CF8F7A08C0F6720929E83&dn=x&tr={tr}");
        let (hash, uri) = magnet(&href, "Il gladiatore II (2024) [1080p]").unwrap();
        assert_eq!(hash, "7aacee10f0c74153e90cf8f7a08c0f6720929e83");
        assert!(uri.starts_with("magnet:?xt=urn:btih:7aacee10f0c74153e90cf8f7a08c0f6720929e83&dn=Il+gladiatore"), "{uri}");
        assert!(uri.contains("tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"));
        assert!(!uri.contains("evil"));
        assert_eq!(magnet("magnet:?xt=urn:btih:PJ7O4EHQ6RAVH2IM7D3QRDAPM4QJFHUD", "x").unwrap().0.len(), 40);
        assert!(magnet("magnet:?xt=urn:btih:zz", "x").is_none());
        assert!(magnet("https://x/?xt=urn:btih:7aacee10f0c74153e90cf8f7a08c0f6720929e83", "x").is_some_and(|(_, u)| u.starts_with("magnet:")));
    }
    #[test]
    fn reads_italian_audio_from_a_real_details_page() {
        // Untracked capture of the Chernobyl 2160p MeM listing, whose name
        // carries no language but whose description lists ITA audio.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/private/icb-details-chernobyl-2160p.html");
        let Ok(html) = std::fs::read_to_string(path) else {
            eprintln!("skipping: {path} not present");
            return;
        };
        let d = parse_description(&html).unwrap();
        let l = crate::release::description_languages(&d);
        assert!(l.audio_it && l.audio_en, "{d}");
    }
    #[test]
    fn extracts_description_text() {
        let html = r#"<html><body><a href="logout.php">x</a><table>
            <tr><td class="header">Nome</td><td class="lista">Chernobyl S01 2160p</td></tr>
            <tr><td align="right" class="header" valign="top">Descrizione
              </td><td class="lista"><div>Trama</div><br />Audio 1:<br /> ITA AC-3 6ch<br /><br />Sottotitoli:<br /> ENG
              <table><tr><td>Audio #2&lt;br &#47;&gt;Lingua &#58; Inglese&lt;br &#47;&gt;</td></tr></table></td></tr>
            </table></body></html>"#;
        let d = parse_description(html).unwrap();
        assert!(d.contains("Audio 1:\n ITA AC-3 6ch\n"), "{d}");
        assert!(d.contains("Audio #2\nLingua : Inglese\n"), "{d}");
        assert!(!d.contains("Chernobyl S01"));
        let l = crate::release::description_languages(&d);
        assert!(l.audio_it && l.audio_en);
        assert!(parse_description("<html><table><tr><td>x</td></tr></table></html>").is_none());
    }
    #[test]
    fn parses_sizes() {
        assert_eq!(size("1.50 GB"), Some(1610612736));
        assert_eq!(size("4,37 GB"), Some((4.37 * 1073741824f64) as u64));
        assert_eq!(size("700 MB"), Some(734003200));
        assert_eq!(size("12 parsecs"), None);
    }
    #[test]
    fn parses_synthetic_results_and_rejects_foreign_links() {
        let html = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/icb-synthetic.html")).unwrap();
        let base = Url::parse("https://ilcorsaroblu.org/").unwrap();
        let page = parse_results(&html, &base).unwrap();
        assert_eq!(page.releases.len(), 2, "{:#?}", page.releases);
        let r = &page.releases[0];
        assert_eq!(r.name, "Il Gladiatore (2000) 2160p WEB-DL HDR ITA ENG");
        assert_eq!((r.seeders, r.leechers, r.size_bytes), (12, 3, (18.40 * 1073741824f64) as u64));
        assert_eq!(r.implied_resolution, Some(2160));
        assert_eq!(r.info_hash.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        assert!(r.download_url.starts_with("https://ilcorsaroblu.org/download.php?id=") && r.magnet.is_none());
        let m = &page.releases[1];
        assert_eq!(m.id, "icb:89abcdef0123456789abcdef0123456789abcdef");
        assert!(m.download_url.is_empty());
        let uri = m.magnet.as_deref().unwrap();
        assert!(uri.contains("tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce") && !uri.contains("evil"), "{uri}");
        assert!(page.truncated);
    }
}
