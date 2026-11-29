//! Release-name parsing and ranking. Pure functions: no I/O.
//!
//! Tracker text is untrusted. It only feeds these parsers and is never used
//! to build file names, URLs, commands or notification bodies.
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Unknown,
    Dvd,
    Hdtv,
    WebRip,
    WebDl,
    BluRay,
    Remux,
}
impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Remux => "Remux",
            Self::BluRay => "BluRay",
            Self::WebDl => "WEB-DL",
            Self::WebRip => "WEBRip",
            Self::Hdtv => "HDTV",
            Self::Dvd => "DVD",
            Self::Unknown => "",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Parsed {
    pub resolution: Option<u16>,
    pub source: Option<Source>,
    pub hdr: bool,
    pub dv: bool,
    pub audio_it: bool,
    pub audio_en: bool,
    pub multi: bool,
    pub sub_it: bool,
    pub low_quality: bool,
    pub disc: bool,
    pub three_d: bool,
    pub years: Vec<u16>,
    /// Inclusive season range, when the name declares one.
    pub seasons: Option<(u16, u16)>,
    /// Inclusive episode range, when the name declares one.
    pub episodes: Option<(u16, u16)>,
    pub complete: bool,
    pub ongoing: bool,
}

fn re(s: &str) -> Regex {
    Regex::new(s).expect("static regex")
}
macro_rules! rx {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}
rx!(RES_P, r"(?i)\b(2160|1080|720|576|480)[pi]\b");
rx!(RES_4K, r"(?i)\b(4k|uhd)\b");
rx!(REMUX, r"(?i)\b(bd)?remux\b");
rx!(BLURAY, r"(?i)\b(blu-?ray|bd-?rip|br-?rip|bdmux|bd)\b");
rx!(WEBDL, r"(?i)\b(web-?dl|webdl|dlmux|dl-?mux)\b");
rx!(WEBRIP, r"(?i)\b(web-?rip|webmux|web)\b");
rx!(HDTV, r"(?i)\b(hdtv(rip|mux)?|sat-?rip|dvb-?rip|dtt-?rip)\b");
rx!(DVD, r"(?i)\b(dvd(rip|mux|5|9|r)?)\b");
rx!(LOWQ, r"(?i)\b(cam(rip)?|hd-?cam|hd-?ts|ts|telesync|tc|telecine|hd-?tc|scr|screener|dvd-?scr|bd-?scr|md|ld|line\s?dubbed)\b");
rx!(DISC, r"(?i)\b(bdmv|iso|bd25|bd50|bd66|bd100|full\s?bd|complete\s?(uhd\s?)?blu-?ray|uhd\s?bd|disc\s?\d)\b");
rx!(THREE_D, r"(?i)\b(3d|h?-?sbs|half-?sbs|h-?ou|half-?ou)\b");
rx!(HDR, r"(?i)\b(?:hdr10plus|hdr10|hdr|hlg)\b|\bhdr10\+");
rx!(DV, r"(?i)\b(dv|dovi|dolby\s?vision)\b");
// A subtitle marker followed by its whole language list ("Subs ENG ITA",
// "Sub-ITA", "SUBITA", "Multi-Sub"): none of it describes audio.
rx!(SUBLIST, r"(?i)\bmulti-?subs?\b|\b(?:sub(?:s|bed|titles?)?|sottotitol\w*)(?:[\s._,/+&-]*(?:ita|italian|italiano|eng|english|fre|fra|french|ger|deu|german|spa|esp|spanish|por|multi|forced|forzati|nordic|jap|jpn))+\b");
rx!(AUDIO_IT, r"(?i)\b(ita|italian|italiano)\b");
rx!(AUDIO_EN, r"(?i)\b(eng|english|inglese)\b");
rx!(MULTI, r"(?i)\bmulti\b");
rx!(YEAR, r"\b(19[2-9]\d|20[0-4]\d)\b");
rx!(SEASON_RANGE, r"(?i)\bS(\d{1,2})\s?-\s?S?(\d{1,2})\b");
rx!(SXXEYY, r"(?i)\bS(\d{1,2})\s?E(\d{1,3})(?:\s?-\s?E?(\d{1,3}))?\b");
rx!(SXX, r"(?i)\bS(\d{1,2})\b");
rx!(NXNN, r"(?i)\b(\d{1,2})x(\d{1,3})(?:\s?-\s?(?:\d{1,2}x)?(\d{1,3}))?\b");
rx!(STAGIONE, r"(?i)\b(?:stagion[ei]|seasons?)\s?(\d{1,2})(?:\s?(?:-|a|al|e|to)\s?(\d{1,2}))?\b");
rx!(EP_RANGE, r"(?i)\b(?:episodi|ep|eps|puntate)\s?(\d{1,3})\s?-\s?(\d{1,3})\b");
rx!(EP_OF, r"\b(\d{1,3})\s?-\s?(\d{1,3})\s?/\s?(\d{1,3})\b");
rx!(COMPLETE, r"(?i)\b(serie\s+completa|complete\s+series|completa|complete)\b");
rx!(ONGOING, r"(?i)\b(in\s+corso|in\s+pausa|ongoing)\b");

fn num(m: Option<regex::Match>) -> Option<u16> {
    m.and_then(|m| m.as_str().parse().ok())
}
fn ordered(a: u16, b: u16) -> Option<(u16, u16)> {
    (a <= b).then_some((a, b))
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Languages {
    pub audio_it: bool,
    pub audio_en: bool,
    pub multi: bool,
    pub sub_it: bool,
}
/// Audio-language evidence. Subtitle lists are removed first, so
/// "ENG Subs ITA" is English audio with Italian subtitles.
pub fn languages(s: &str) -> Languages {
    let sub_it = SUBLIST
        .find_iter(s)
        .any(|m| AUDIO_IT.is_match(m.as_str()) || m.as_str().to_lowercase().contains("subita"));
    let audio = SUBLIST.replace_all(s, " ");
    Languages {
        audio_it: AUDIO_IT.is_match(&audio),
        audio_en: AUDIO_EN.is_match(&audio),
        multi: MULTI.is_match(&audio),
        sub_it,
    }
}

/// Audio-language evidence from a tracker description, one line per <br>.
/// Only audio sections count: an uploader template ("Audio 1:" followed by
/// "ITA AC-3 6ch") or MediaInfo ("Audio #1" ... "Lingua : Italiano").
/// Subtitle/text/video sections and free prose are ignored, so "Sottotitoli:
/// ITA" or a MediaInfo "Testo #1 ... Lingua : Italiano" never counts as audio.
pub fn description_languages(text: &str) -> Languages {
    static AUDIO_HEAD: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?i)^(?:audio|traccia\s+audio|tracce\s+audio|lingua\s+audio|audio\s+language)\s*(?:#?\s*\d{1,2})?\s*(?:([:=-])\s*(.*))?$")
    });
    static OTHER_HEAD: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?i)^(?:testo|text|sottotitoli|subtitles?|subs?|video|menu|generale|general|sorgente|source|risoluzione|resolution|immagine|image|trama|plot|note|info)\b")
    });
    static LANGUAGE_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:lingua|language)\s*:\s*(.+)$"));
    let mut out = Languages::default();
    let mut found = |v: &str| {
        out.audio_it |= AUDIO_IT.is_match(v);
        out.audio_en |= AUDIO_EN.is_match(v);
    };
    // None: outside audio. Some(true): the next non-empty line is the
    // header's value ("Audio 1:" then "ITA AC-3"). Some(false): inside it.
    let mut audio: Option<bool> = None;
    for line in text.lines().map(|l| l.replace('\u{a0}', " ")).map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")) {
        if line.is_empty() {
            continue;
        }
        if let Some(c) = AUDIO_HEAD.captures(&line) {
            // "Audio 1:" (template) takes its value from the next line;
            // MediaInfo's "Audio #1" has no colon and only keyed lines count.
            let rest = c.get(2).map_or("", |m| m.as_str()).trim();
            found(rest);
            audio = Some(c.get(1).is_some() && rest.is_empty());
        } else if OTHER_HEAD.is_match(&line) {
            audio = None;
        } else if let Some(first) = audio {
            if first {
                found(&line);
            } else if let Some(c) = LANGUAGE_KEY.captures(&line) {
                found(&c[1]);
            }
            audio = Some(false);
        }
    }
    out
}

pub fn parse(name: &str) -> Parsed {
    let s = name.replace('_', " ");
    let mut p = Parsed {
        resolution: RES_P
            .captures(&s)
            .and_then(|c| num(c.get(1)))
            .or_else(|| RES_4K.is_match(&s).then_some(2160)),
        ..Default::default()
    };
    p.source = if REMUX.is_match(&s) {
        Some(Source::Remux)
    } else if WEBDL.is_match(&s) {
        Some(Source::WebDl)
    } else if BLURAY.is_match(&s) {
        Some(Source::BluRay)
    } else if WEBRIP.is_match(&s) {
        Some(Source::WebRip)
    } else if HDTV.is_match(&s) {
        Some(Source::Hdtv)
    } else if DVD.is_match(&s) {
        Some(Source::Dvd)
    } else {
        None
    };
    p.low_quality = LOWQ.is_match(&s);
    p.disc = DISC.is_match(&s) && p.source != Some(Source::Remux);
    p.three_d = THREE_D.is_match(&s);
    p.hdr = HDR.is_match(&s);
    p.dv = DV.is_match(&s);
    let l = languages(&s);
    (p.audio_it, p.audio_en, p.multi, p.sub_it) = (l.audio_it, l.audio_en, l.multi, l.sub_it);
    p.years = YEAR
        .captures_iter(&s)
        .filter_map(|c| num(c.get(1)))
        .filter(|y| !matches!(y, 1080 | 2160))
        .collect();
    p.complete = COMPLETE.is_match(&s);
    p.ongoing = ONGOING.is_match(&s);
    if let Some(c) = SEASON_RANGE.captures(&s) {
        p.seasons = ordered(num(c.get(1)).unwrap_or(0), num(c.get(2)).unwrap_or(0));
    }
    if let Some(c) = SXXEYY.captures(&s) {
        let season = num(c.get(1)).unwrap_or(0);
        p.seasons.get_or_insert((season, season));
        let a = num(c.get(2)).unwrap_or(0);
        p.episodes = ordered(a, num(c.get(3)).unwrap_or(a));
    } else if let Some(c) = NXNN.captures(&s) {
        let season = num(c.get(1)).unwrap_or(0);
        p.seasons.get_or_insert((season, season));
        let a = num(c.get(2)).unwrap_or(0);
        p.episodes = ordered(a, num(c.get(3)).unwrap_or(a));
    }
    if p.seasons.is_none() {
        if let Some(c) = STAGIONE.captures(&s) {
            let a = num(c.get(1)).unwrap_or(0);
            p.seasons = ordered(a, num(c.get(2)).unwrap_or(a));
        } else if let Some(c) = SXX.captures(&s) {
            let a = num(c.get(1)).unwrap_or(0);
            p.seasons = Some((a, a));
        }
    }
    if p.episodes.is_none() {
        if let Some(c) = EP_RANGE.captures(&s) {
            p.episodes = ordered(num(c.get(1)).unwrap_or(0), num(c.get(2)).unwrap_or(0));
        } else if let Some(c) = EP_OF.captures(&s) {
            let (a, b, total) = (
                num(c.get(1)).unwrap_or(0),
                num(c.get(2)).unwrap_or(0),
                num(c.get(3)).unwrap_or(0),
            );
            if !(a == 1 && b == total) {
                p.episodes = ordered(a, b);
            }
        }
    }
    p
}

/// Lowercase, strip diacritics, turn punctuation into spaces, collapse runs.
pub fn norm(s: &str) -> String {
    let stripped: String = s
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect::<String>()
        .to_lowercase();
    stripped
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

const EDITION: &[&str] = &[
    "extended", "estesa", "versione", "director", "directors", "cut", "uncut", "integrale",
    "remastered", "rimasterizzato", "restaurato", "theatrical", "cinematografica", "imax",
    "edition", "edizione", "final", "ultimate", "collector", "special", "speciale", "version", "ed",
    "open", "matte", "rimasterizzata", "restaurata", "s",
];
const TECH_PREFIXES: &[&str] = &[
    "2160p", "1080p", "1080i", "720p", "576p", "480p", "4k", "uhd", "bluray", "blu", "bdrip",
    "brrip", "bdmux", "bd", "remux", "bdremux", "web", "webdl", "webrip", "webmux", "dlmux",
    "hdtv", "hdtvrip", "hdtvmux", "dvdrip", "dvd", "x264", "x265", "h264", "h265", "hevc", "avc",
    "av1", "ita", "italian", "italiano", "eng", "english", "multi", "sub", "subs", "subita",
    "ac3", "eac3", "dts", "aac", "ddp", "dd", "truehd", "atmos", "hdr", "hdr10", "dv", "dovi",
    "10bit", "8bit", "stagione", "stagioni", "season", "seasons", "serie", "completa",
    "complete", "mkv", "mp4", "sdr", "repack", "proper", "dual", "audio", "fullhd", "fhd",
];
fn is_tech(token: &str) -> bool {
    static SEASONISH: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(s\d{1,2}(e\d{1,3})?|\d{1,2}x\d{1,3}|e\d{1,3})$"));
    TECH_PREFIXES.contains(&token)
        || SEASONISH.is_match(token)
        || (token.len() == 4 && YEAR.is_match(token))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleMatch {
    Exact,
    Partial,
    None,
}
/// The release name must start with a known title. Whatever follows, up to
/// the first technical token, may only be edition words or another known
/// title ("Il Gladiatore - Gladiator 2000"); anything else is a partial
/// match that is listed but never chosen automatically.
#[cfg(test)]
fn title_match(release_name: &str, names: &[String]) -> TitleMatch {
    split_title(release_name, names).0
}
/// The match quality plus the normalized text after the matched title,
/// so title words ("The Italian Job") never count as language evidence.
pub fn split_title(release_name: &str, names: &[String]) -> (TitleMatch, String) {
    let normalized = norm(release_name);
    let tokens: Vec<&str> = normalized.split(' ').collect();
    let known: Vec<String> = names.iter().map(|n| norm(n)).filter(|n| !n.is_empty()).collect();
    let mut best = (TitleMatch::None, normalized.clone());
    for name in &known {
        let nt: Vec<&str> = name.split(' ').collect();
        if tokens.len() < nt.len() || tokens[..nt.len()] != nt[..] {
            continue;
        }
        let after = tokens[nt.len()..].join(" ");
        let rest: Vec<&str> = tokens[nt.len()..]
            .iter()
            .take_while(|t| !is_tech(t))
            .filter(|t| !EDITION.contains(t))
            .copied()
            .collect();
        if rest.is_empty() || known.contains(&rest.join(" ")) {
            return (TitleMatch::Exact, after);
        }
        best = (TitleMatch::Partial, after);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn parses_italian_movie_releases() {
        let p = parse("Il Gladiatore (2000) 2160p H265 UHD BDRemux HDR DV ITA ENG DTS-HD MA");
        assert_eq!(p.resolution, Some(2160));
        assert_eq!(p.source, Some(Source::Remux));
        assert!(p.hdr && p.dv && p.audio_it && p.audio_en && !p.disc);
        assert_eq!(p.years, vec![2000]);
        let p = parse("Oppenheimer.2023.iTALiAN.ENGLiSH.1080p.WEB-DL.DDP5.1.H.264-MeM");
        assert_eq!(p.resolution, Some(1080));
        assert_eq!(p.source, Some(Source::WebDl));
        assert!(p.audio_it && p.audio_en && !p.hdr);
        let p = parse("Dune Parte Due 2024 DLMux 2160p E-AC3+AC3 ITA ENG SUBS HDR10+");
        assert_eq!(p.source, Some(Source::WebDl));
        assert!(p.hdr && p.audio_it);
    }
    #[test]
    fn subtitles_are_not_audio() {
        let p = parse("Past Lives 2023 1080p WEB-DL ENG SUB ITA");
        assert!(p.sub_it && !p.audio_it && p.audio_en);
        let p = parse("Film 2020 1080p BluRay x264 ENG Sub-ITA");
        assert!(p.sub_it && !p.audio_it);
        let p = parse("Film 2020 1080p BluRay x264 iTA ENG Sub ITA ENG");
        assert!(p.audio_it && p.sub_it);
        let p = parse("Film 2020 1080p WEB-DL ENG AC3 Subs ENG ITA");
        assert!(!p.audio_it && p.sub_it && p.audio_en);
        let p = parse("Film 2020 2160p WEB-DL ENG Multi-Sub");
        assert!(!p.multi && !p.audio_it);
        let p = parse("Film 2020 1080p WEB-DL ENG SUBITA");
        assert!(!p.audio_it && p.sub_it);
        let p = parse("Film 2020 1080p MULTI ITA ENG");
        assert!(p.multi && p.audio_it);
        let names = vec!["The Italian Job".to_string()];
        let (m, after) = split_title("The Italian Job 2003 1080p BluRay ENG", &names);
        assert_eq!(m, TitleMatch::Exact);
        assert!(!languages(&after).audio_it);
        assert!(!parse("Fargo 1996 Versione Integrale 1080p ITA").complete);
    }
    #[test]
    fn reads_audio_languages_from_descriptions() {
        // Shape of the real Chernobyl 2160p MeM listing (name has no ITA).
        let d = "Trama bla bla italiano\nSorgente Video:\n Chernobyl.S01.2160p\n\nSorgente Audio:\n Sky\n\n\
                 Audio 1:\n ITA AC-3 6ch @348kb/s\n\nAudio 2:\n ENG AC-3 6ch\n\nSottotitoli:\n ITA FULL, ITA FORCED\n";
        let l = description_languages(d);
        assert!(l.audio_it && l.audio_en);
        let mi = "Video\nID : 1\n\nAudio #1\nID : 2\nFormato : AC-3\nTitolo : ITA\nLingua\u{a0}\u{a0}: Italiano\n\n\
                  Audio #2\nID : 3\nLingua : Inglese\n\nTesto #1\nLingua : Italiano\n";
        let l = description_languages(mi);
        assert!(l.audio_it && l.audio_en);
        assert!(description_languages("Audio: ITA AC3 5.1, ENG DTS").audio_it);
        assert!(!description_languages("Language : Italian").audio_it);
        // Italian subtitles, Italian prose or a title "ITA" are not audio.
        let subs = "Audio #1\nTitolo : ITA\nLingua : English\n\nTesto #1\nLingua : Italiano\nSottotitoli:\n ITA\n";
        let l = description_languages(subs);
        assert!(!l.audio_it && l.audio_en);
        assert!(!description_languages("Serie in italiano, bellissima\nSottotitoli: ITA").audio_it);
        assert!(!description_languages("Audio 1:\n ENG DTS\nNote: italiano in arrivo").audio_it);
    }
    #[test]
    fn flags_cams_mic_dubs_discs_and_3d() {
        assert!(parse("Film 2024 iTALiAN MD HDCAM x264").low_quality);
        assert!(parse("Film 2024 iTA TS 720p").low_quality);
        assert!(parse("Film 2024 COMPLETE UHD BLURAY ITA").disc);
        assert!(parse("Film 2024 BD50 ITA").disc);
        assert!(!parse("Film 2024 UHD BD Remux ITA").disc);
        assert!(parse("Avatar 2009 3D H-SBS 1080p ITA").three_d);
        assert!(!parse("Film 2020 1080p DTS-HD ITA").low_quality);
    }
    #[test]
    fn explicit_resolution_beats_4k_marketing() {
        assert_eq!(parse("Il Padrino 1972 1080p BluRay 4K Restaurato ITA").resolution, Some(1080));
        assert_eq!(parse("Film 2021 UHD HDR ITA").resolution, Some(2160));
        assert_eq!(parse("Film 2021 ITA").resolution, None);
    }
    #[test]
    fn parses_tv_season_markers() {
        let p = parse("Breaking Bad S01 1080p BluRay x265 ITA ENG");
        assert_eq!((p.seasons, p.episodes), (Some((1, 1)), None));
        let p = parse("The Office - Stagione 3 (2006) 1080p WEB-DL ITA");
        assert_eq!(p.seasons, Some((3, 3)));
        let p = parse("Dark S01-S03 Completa 2160p NF WEB-DL ITA GER");
        assert_eq!(p.seasons, Some((1, 3)));
        assert!(p.complete);
        let p = parse("Serie S02E01-08 1080p WEB-DL ITA");
        assert_eq!((p.seasons, p.episodes), (Some((2, 2)), Some((1, 8))));
        let p = parse("Serie 2x05 720p HDTV ITA");
        assert_eq!((p.seasons, p.episodes), (Some((2, 2)), Some((5, 5))));
        let p = parse("Serie Stagioni 1-4 1080p ITA");
        assert_eq!(p.seasons, Some((1, 4)));
        let p = parse("Serie S03 [IN CORSO] 01-05/10 1080p WEB ITA");
        assert_eq!((p.seasons, p.episodes), (Some((3, 3)), Some((1, 5))));
        assert!(p.ongoing);
        let p = parse("Serie S03 01-10/10 1080p WEB ITA");
        assert_eq!(p.episodes, None);
        assert_eq!(parse("Il Gladiatore (2000) 2160p ITA").seasons, None);
    }
    #[test]
    fn matches_titles_strictly() {
        let gl = names(&["Il gladiatore", "Gladiator"]);
        assert_eq!(title_match("Il Gladiatore (2000) 2160p ITA", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il.Gladiatore.Extended.2000.1080p", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il Gladiatore - Gladiator 2000 1080p", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Gladiator.2000.REMASTERED.1080p", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il gladiatore [Extended Version] (2000) UHD BluRay", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il Gladiatore Ed Estesa (2000) ITA ENG", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il Gladiatore (2000) EXTENDED OPEN MATTE 1080p", &gl), TitleMatch::Exact);
        assert_eq!(title_match("Il Gladiatore II 2024 2160p", &gl), TitleMatch::Partial);
        assert_eq!(title_match("Il Postino 1994 1080p", &gl), TitleMatch::None);
        let br = names(&["Blade Runner 2049"]);
        assert_eq!(title_match("Blade Runner 2049 (2017) 2160p ITA", &br), TitleMatch::Exact);
        assert!(!parse("Film 2010 720p HDRip ITA").hdr);
        assert!(parse("Film 2010 2160p HDR10+ ITA").hdr);
        let n1917 = names(&["1917"]);
        assert_eq!(title_match("1917 (2019) 2160p UHD ITA", &n1917), TitleMatch::Exact);
        let lu = names(&["L'ultimo samurai", "The Last Samurai"]);
        assert_eq!(title_match("L'ultimo Samurai 2003 1080p ITA", &lu), TitleMatch::Exact);
        assert_eq!(title_match("The Last Samurai 2003 1080p", &lu), TitleMatch::Exact);
        let bb = names(&["Breaking Bad"]);
        assert_eq!(title_match("Breaking Bad S01 1080p ITA", &bb), TitleMatch::Exact);
        assert_eq!(title_match("Breaking Bad - Stagione 2 (2009) ITA", &bb), TitleMatch::Exact);
        assert_eq!(norm("Amélie, è già"), "amelie e gia");
    }
}
