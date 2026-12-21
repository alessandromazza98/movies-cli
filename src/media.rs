//! File selection, ffprobe verification, Jellyfin naming and hardlink import.
use crate::{
    error::{Error, Result},
    tmdb::Kind,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{Duration, Instant},
};

const MIB: u64 = 1024 * 1024;
const VIDEO: &[&str] = &["mkv", "mp4", "m4v", "avi", "ts", "m2ts", "mov", "webm"];
const SUBTITLE: &[&str] = &["srt", "ass", "ssa", "sup", "vtt"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Video,
    Subtitle,
    Other,
}
pub fn ext(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let (_, e) = name.rsplit_once('.')?;
    Some(e.to_ascii_lowercase())
}
pub fn kind(path: &str) -> FileKind {
    match ext(path).as_deref() {
        Some(e) if VIDEO.contains(&e) => FileKind::Video,
        Some(e) if SUBTITLE.contains(&e) => FileKind::Subtitle,
        _ => FileKind::Other,
    }
}
fn is_sample(path: &str) -> bool {
    path.to_lowercase()
        .split(['/', '.', ' ', '-', '_'])
        .any(|t| matches!(t, "sample" | "samples" | "trailer" | "trailers"))
}

static SXXEYY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bS(\d{1,2})\s?E(\d{1,3})(?:\s?-?\s?E(\d{1,3}))?").unwrap());
static NXNN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(\d{1,2})x(\d{2,3})\b").unwrap());
static SEASON_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:stagione|season|s)\s?(\d{1,2})\b").unwrap());
static EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:e|ep|episodio|episode|puntata)\s?(\d{1,3})\b").unwrap());

/// Map a file path to (season, first episode, last episode). `hint` is the
/// only season a single-season torrent can contain.
pub fn episode_of(path: &str, hint: Option<u16>) -> Option<(u16, u16, u16)> {
    let clean = path.replace('_', " ");
    let file = clean.rsplit('/').next().unwrap_or(&clean);
    let n = |m: Option<regex::Match>| m.and_then(|m| m.as_str().parse::<u16>().ok());
    for hay in [file, clean.as_str()] {
        if let Some(c) = SXXEYY.captures(hay) {
            let (s, a) = (n(c.get(1))?, n(c.get(2))?);
            return Some((s, a, n(c.get(3)).filter(|b| *b >= a).unwrap_or(a)));
        }
    }
    if let Some(c) = NXNN.captures(file) {
        let (s, a) = (n(c.get(1))?, n(c.get(2))?);
        return Some((s, a, a));
    }
    let dirs = &clean[..clean.len() - file.len()];
    let season = SEASON_DIR.captures_iter(dirs).last().and_then(|c| n(c.get(1))).or(hint)?;
    let ep = EPISODE.captures(file).and_then(|c| n(c.get(1)))?;
    Some((season, ep, ep))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Selection {
    /// Torrent-relative paths ("root/dir/file") to import.
    pub wanted: Vec<String>,
    pub bytes: u64,
    pub videos: usize,
}
/// Choose the files to import: feature videos and
/// subtitles for movies, requested-season episodes for TV. Everything else
/// (samples, archives, executables, extras) is never imported.
pub fn select_files(files: &[(String, u64)], kind: Kind, seasons: &[u16], single_season: Option<u16>) -> Result<Selection> {
    let mut wanted = Vec::new();
    // Private torrents must be downloaded in full, even for one requested season.
    let bytes = files.iter().try_fold(0u64, |sum, (_, n)| sum.checked_add(*n))
        .ok_or_else(|| Error::invalid("Torrent size overflow"))?;
    let mut videos = 0;
    for (path, size) in files {
        let keep = match (self::kind(path), kind) {
            (FileKind::Video, Kind::Movie) => !is_sample(path) && *size >= 300 * MIB,
            (FileKind::Video, Kind::Tv) => {
                !is_sample(path)
                    && *size >= 50 * MIB
                    && episode_of(path, single_season).is_some_and(|(s, _, _)| seasons.contains(&s))
            }
            (FileKind::Subtitle, Kind::Movie) => *size <= 50 * MIB,
            (FileKind::Subtitle, Kind::Tv) => {
                *size <= 50 * MIB && episode_of(path, single_season).is_some_and(|(s, _, _)| seasons.contains(&s))
            }
            (FileKind::Other, _) => false,
        };
        if keep {
            if self::kind(path) == FileKind::Video {
                videos += 1;
            }
            wanted.push(path.clone());
        }
    }
    if videos == 0 {
        return Err(Error::rejected(
            "no_video_files",
            "The torrent contains no video file for the requested title or seasons",
        ));
    }
    if kind == Kind::Movie && videos > 1 {
        // One feature per movie: keep the largest video (extra cuts, lower
        // resolutions and featurettes are never imported) plus subtitles.
        let size = |p: &str| files.iter().find(|(f, _)| f == p).map_or(0, |(_, s)| *s);
        let feature = wanted
            .iter()
            .filter(|p| self::kind(p) == FileKind::Video)
            .max_by_key(|p| size(p))
            .cloned()
            .expect("videos > 0");
        wanted.retain(|p| self::kind(p) != FileKind::Video || *p == feature);
        videos = 1;
    }
    Ok(Selection { wanted, bytes, videos })
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub dv_profile: Option<u8>,
    /// ISO 639 codes as tagged in the file ("und" when untagged).
    pub audio: Vec<String>,
}
pub fn parse_probe(json: &[u8]) -> Result<Probe> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|_| Error::rejected("unreadable_media", "ffprobe output is not JSON"))?;
    let streams = v["streams"].as_array().ok_or_else(|| Error::rejected("unreadable_media", "ffprobe found no streams"))?;
    let mut p = Probe::default();
    for s in streams {
        match s["codec_type"].as_str() {
            Some("video") if s["disposition"]["attached_pic"] != 1 && p.width == 0 => {
                p.width = s["width"].as_u64().unwrap_or(0) as u32;
                p.height = s["height"].as_u64().unwrap_or(0) as u32;
                p.codec = s["codec_name"].as_str().unwrap_or("").chars().take(20).collect();
                p.dv_profile = s["side_data_list"].as_array().and_then(|l| {
                    l.iter().find_map(|d| d["dv_profile"].as_u64().map(|x| x.min(255) as u8))
                });
            }
            Some("audio") => p.audio.push(
                s["tags"]["language"].as_str().unwrap_or("und").to_ascii_lowercase().chars().take(8).collect(),
            ),
            _ => {}
        }
    }
    if p.width == 0 {
        return Err(Error::rejected("unreadable_media", "No video stream found"));
    }
    Ok(p)
}
/// Run ffprobe with a hard deadline; the file is untrusted input.
pub fn probe(path: &Path) -> Result<Probe> {
    let mut child = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::internal("ffprobe is not installed or cannot start"))?;
    let mut out = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut out, 4 * MIB), &mut b).map(|_| b)
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new("probe_timeout", "ffprobe exceeded 120 seconds", 7).retryable());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = reader.join().map_err(|_| Error::internal("ffprobe reader failed"))??;
    if !status.success() {
        return Err(Error::rejected("unreadable_media", "ffprobe could not read the video file"));
    }
    parse_probe(&out)
}
pub fn resolution_class(p: &Probe) -> u16 {
    if p.width >= 3200 || p.height >= 1800 {
        2160
    } else if p.width >= 1800 || p.height >= 1000 {
        1080
    } else if p.width >= 1200 || p.height >= 700 {
        720
    } else {
        480
    }
}
/// Hard checks return Err(rejected); soft findings are returned as warnings.
/// `forced` (the owner chose this release explicitly) turns the quality and
/// language rejections into warnings; an audio-less file is still rejected.
pub fn verify(p: &Probe, min_resolution: u16, language: &str, allow_dv7: bool, forced: bool) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let hard = |e: Error, warnings: &mut Vec<String>| -> Result<()> {
        if forced {
            warnings.push(e.code);
            Ok(())
        } else {
            Err(e)
        }
    };
    if p.audio.is_empty() {
        return Err(Error::rejected("no_audio", "The video has no audio track"));
    }
    if resolution_class(p) < min_resolution {
        hard(
            Error::rejected(
                "resolution_below_minimum",
                format!("Video is {}x{}, below the {min_resolution}p minimum", p.width, p.height),
            ),
            &mut warnings,
        )?;
    }
    if p.dv_profile == Some(7) && !allow_dv7 {
        hard(
            Error::rejected(
                "dv_profile7_unplayable",
                "Dolby Vision profile 7 is not confirmed playable on the Google TV Streamer",
            ),
            &mut warnings,
        )?;
    }
    let wanted: &[&str] = if language == "it" { &["ita", "it", "italian"] } else { &["eng", "en", "english"] };
    let tagged: Vec<&String> = p.audio.iter().filter(|l| !matches!(l.as_str(), "und" | "")).collect();
    if tagged.is_empty() {
        warnings.push("audio_language_unverified".into());
    } else if !tagged.iter().any(|l| wanted.contains(&l.as_str())) {
        hard(
            Error::rejected(
                "requested_audio_missing",
                format!("No {language} audio track; tagged tracks: {}", tagged.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")),
            ),
            &mut warnings,
        )?;
    }
    Ok(warnings)
}

/// One path component, safe for any filesystem and free of control chars.
pub fn safe_component(s: &str, fallback: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { ' ' } else { c })
        .collect();
    let mut out = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    out = out.trim_matches(|c: char| c == '.' || c == ' ').to_string();
    if out.len() > 100 {
        let mut end = 100;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out = out.trim_end().to_string();
    }
    if out.is_empty() { fallback.to_string() } else { out }
}
pub fn title_folder(title: &str, year: Option<u16>, tmdb_id: u64) -> String {
    let t = safe_component(title, "Untitled");
    match year {
        Some(y) => format!("{t} ({y}) [tmdbid-{tmdb_id}]"),
        None => format!("{t} [tmdbid-{tmdb_id}]"),
    }
}
/// Jellyfin groups "Folder - label.ext" files in a movie folder as versions.
pub fn movie_file(folder: &str, label: &str, ext: &str) -> String {
    format!("{folder} - {label}.{ext}")
}
pub fn episode_file(title: &str, year: Option<u16>, s: u16, a: u16, b: u16, ext: &str) -> String {
    let t = safe_component(title, "Untitled");
    let base = match year {
        Some(y) => format!("{t} ({y})"),
        None => t,
    };
    if b > a {
        format!("{base} S{s:02}E{a:02}-E{b:02}.{ext}")
    } else {
        format!("{base} S{s:02}E{a:02}.{ext}")
    }
}
/// ".it", ".en.forced" etc. derived only from known tokens in the name.
pub fn subtitle_tags(path: &str) -> String {
    let lower = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let tokens: Vec<&str> = lower.split(['.', ' ', '_', '-', '[', ']', '(', ')']).collect();
    let mut tags = String::new();
    if tokens.iter().any(|t| matches!(*t, "ita" | "it" | "italian" | "italiano")) {
        tags.push_str(".it");
    } else if tokens.iter().any(|t| matches!(*t, "eng" | "en" | "english")) {
        tags.push_str(".en");
    }
    if tokens.contains(&"forced") || tokens.contains(&"forzati") {
        tags.push_str(".forced");
    }
    tags
}

/// Resolve a torrent-relative name inside `root`, refusing traversal,
/// absolute paths, backslashes and symlink escapes.
pub fn contained(root: &Path, name: &str) -> Result<PathBuf> {
    let rel = Path::new(name);
    if name.contains('\\') || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(Error::rejected("unsafe_path", "Torrent file path is unsafe"));
    }
    let root = root.canonicalize()?;
    let p = root.join(rel).canonicalize()?;
    if !p.starts_with(&root) || !p.is_file() {
        return Err(Error::rejected("unsafe_path", "Torrent file path escapes the job directory"));
    }
    Ok(p)
}
/// Hardlink `src` to `dest`. Re-running is a no-op when the link exists;
/// a different file at `dest` is never overwritten.
pub fn link(src: &Path, dest: &Path) -> Result<bool> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(dest) {
        Ok(d) => {
            let s = fs::metadata(src)?;
            if d.dev() == s.dev() && d.ino() == s.ino() {
                Ok(false)
            } else {
                Err(Error::new("destination_exists", "A different file already exists at the library path", 5))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::hard_link(src, dest).map_err(|e| {
                if e.raw_os_error() == Some(18) {
                    Error::internal("Downloads and library are on different filesystems; hardlinks need one filesystem")
                } else {
                    e.into()
                }
            })?;
            Ok(true)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_episode_files() {
        assert_eq!(episode_of("Show/Show.S01E03.1080p.mkv", None), Some((1, 3, 3)));
        assert_eq!(episode_of("Show/Show S02E01E02 ITA.mkv", None), Some((2, 1, 2)));
        assert_eq!(episode_of("Show/Show 1x07 ITA.mkv", None), Some((1, 7, 7)));
        assert_eq!(episode_of("Show/Stagione 2/Episodio 4.mkv", None), Some((2, 4, 4)));
        assert_eq!(episode_of("Show/Ep 4 - Titolo.mkv", Some(3)), Some((3, 4, 4)));
        assert_eq!(episode_of("Show/Bonus.mkv", Some(1)), None);
        assert_eq!(episode_of("Show 1080p/x264.mkv", None), None);
    }
    #[test]
    fn selects_only_wanted_media() {
        const G: u64 = 1024 * MIB;
        let files = vec![
            ("M/M.2160p.mkv".to_string(), 20 * G),
            ("M/M.1080p.mkv".to_string(), 8 * G),
            ("M/Extras/Featurette.mkv".to_string(), G),
            ("M/Sample/m.sample.mkv".to_string(), 80 * MIB),
            ("M/M.ita.srt".to_string(), MIB),
            ("M/codec.exe".to_string(), MIB),
            ("M/info.nfo".to_string(), 1),
        ];
        let s = select_files(&files, Kind::Movie, &[], None).unwrap();
        assert_eq!(s.wanted, vec!["M/M.2160p.mkv", "M/M.ita.srt"]);
        assert_eq!((s.videos, s.bytes), (1, 29 * G + 82 * MIB + 1));
        let tv = vec![
            ("P/S01/P.S01E01.mkv".to_string(), G),
            ("P/S02/P.S02E01.mkv".to_string(), G),
            ("P/S02/P.S02E01.ita.srt".to_string(), MIB),
        ];
        let s = select_files(&tv, Kind::Tv, &[2], None).unwrap();
        assert_eq!(s.bytes, 2 * G + MIB);
        assert_eq!(s.wanted, vec!["P/S02/P.S02E01.mkv", "P/S02/P.S02E01.ita.srt"]);
        assert!(select_files(&files[5..], Kind::Movie, &[], None).is_err());
    }
    #[test]
    fn verifies_probe_results() {
        let p = parse_probe(br#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":3840,"height":1600,
            "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":8}]},
            {"codec_type":"audio","tags":{"language":"ita"}},{"codec_type":"audio","tags":{"language":"eng"}}]}"#).unwrap();
        assert_eq!((resolution_class(&p), p.dv_profile), (2160, Some(8)));
        assert!(verify(&p, 1080, "it", false, false).unwrap().is_empty());
        let mut eng = p.clone();
        eng.audio = vec!["eng".into()];
        assert_eq!(verify(&eng, 1080, "it", false, false).unwrap_err().code, "requested_audio_missing");
        let mut und = p.clone();
        und.audio = vec!["und".into()];
        assert_eq!(verify(&und, 1080, "it", false, false).unwrap(), vec!["audio_language_unverified"]);
        let mut dv7 = p.clone();
        dv7.dv_profile = Some(7);
        assert!(verify(&dv7, 1080, "it", false, false).is_err());
        let mut sd = p;
        (sd.width, sd.height) = (1280, 536);
        assert_eq!(verify(&sd, 1080, "it", false, false).unwrap_err().code, "resolution_below_minimum");
        // Forced: the same findings become warnings; no audio still rejects.
        assert_eq!(verify(&eng, 1080, "it", false, true).unwrap(), vec!["requested_audio_missing"]);
        assert_eq!(verify(&sd, 1080, "it", false, true).unwrap(), vec!["resolution_below_minimum"]);
        assert_eq!(verify(&dv7, 1080, "it", false, true).unwrap(), vec!["dv_profile7_unplayable"]);
        let mut mute = sd.clone();
        mute.audio.clear();
        assert_eq!(verify(&mute, 1080, "it", false, true).unwrap_err().code, "no_audio");
    }
    #[test]
    fn names_are_safe_and_jellyfin_friendly() {
        assert_eq!(title_folder("Mission: Impossible / Dead?", Some(2023), 575264), "Mission Impossible Dead (2023) [tmdbid-575264]");
        assert_eq!(safe_component("..", "x"), "x");
        assert_eq!(episode_file("Breaking Bad", Some(2008), 1, 2, 3, "mkv"), "Breaking Bad (2008) S01E02-E03.mkv");
        assert_eq!(subtitle_tags("M/M.ITA.forced.srt"), ".it.forced");
        assert_eq!(subtitle_tags("M/English.srt"), ".en");
    }
    #[test]
    fn contains_paths_and_links_idempotently() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("job");
        fs::create_dir_all(root.join("M")).unwrap();
        fs::write(root.join("M/a.mkv"), b"x").unwrap();
        assert!(contained(&root, "M/a.mkv").is_ok());
        assert!(contained(&root, "../job/M/a.mkv").is_err());
        assert!(contained(&root, "/etc/passwd").is_err());
        let dest = d.path().join("lib/F/a.mkv");
        assert!(link(&root.join("M/a.mkv"), &dest).unwrap());
        assert!(!link(&root.join("M/a.mkv"), &dest).unwrap());
        fs::write(root.join("M/b.mkv"), b"y").unwrap();
        assert_eq!(link(&root.join("M/b.mkv"), &dest).unwrap_err().code, "destination_exists");
    }
}
