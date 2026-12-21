//! Turns tracker listings into ranked, explained candidates. Pure functions.
use crate::{
    config::Policy,
    release::{self, Parsed, Source, TitleMatch},
    tmdb::{Kind, Title},
    trackers::Release,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub release_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub freeleech_percent: u8,
    pub resolution: Option<u16>,
    pub source: Option<Source>,
    pub hdr: bool,
    pub dv: bool,
    pub title_match: TitleMatch,
    /// TV only: the seasons of this title that the release contains.
    pub covers: Vec<u16>,
    /// TV only: the release holds a subset of a season's episodes.
    pub partial: bool,
    /// Passed every hard filter; can be chosen explicitly with select.
    pub eligible: bool,
    /// Safe to choose without asking (exact title, year, language evidence).
    pub auto: bool,
    /// Machine-readable reasons for every penalty or exclusion.
    pub reasons: Vec<String>,
    #[serde(skip)]
    score: (u16, u8, u8, u8, u8, u8, u8, u8, u64, u64),
}

fn names(t: &Title) -> Vec<String> {
    let mut v = vec![t.title.clone()];
    if t.original_title != t.title {
        v.push(t.original_title.clone());
    }
    v
}
fn source_rank(s: Option<Source>) -> u8 {
    s.map_or(0, |s| s as u8)
}
/// Enough seeders that the download will very likely finish.
const HEALTHY_SEEDERS: u64 = 3;

pub fn evaluate(policy: &Policy, title: &Title, language: &str, requested: &[u16], r: &Release) -> Candidate {
    evaluate_with(policy, title, language, requested, r, None)
}

/// Reasons that only say the name lacks language evidence: the tracker
/// description may settle them.
const LANGUAGE_ONLY: &[&str] =
    &["italian_audio_not_indicated", "english_audio_not_indicated", "language_multi_unverified", "italian_subtitles_only"];
/// Every obstacle is missing language evidence in the name.
pub fn needs_language_evidence(c: &Candidate) -> bool {
    !c.reasons.is_empty() && c.reasons.iter().all(|r| LANGUAGE_ONLY.contains(&r.as_str()))
}

/// `described`: audio languages read from the listing's description, which
/// count as evidence alongside the name.
pub fn evaluate_with(
    policy: &Policy,
    title: &Title,
    language: &str,
    requested: &[u16],
    r: &Release,
    described: Option<release::Languages>,
) -> Candidate {
    let p: Parsed = release::parse(&r.name);
    let mut reasons = Vec::new();
    let mut eligible = true;
    let mut auto = true;
    let mut no = |reasons: &mut Vec<String>, why: &str| {
        reasons.push(why.to_string());
        eligible = false;
    };
    let resolution = p.resolution.or(r.implied_resolution);
    let (tm, after_title) = release::split_title(&r.name, &names(title));
    // Language evidence comes only from text after the title.
    let mut lang = release::languages(&after_title);
    if let Some(d) = described {
        let wanted = if language == "it" { d.audio_it && !lang.audio_it } else { d.audio_en && !lang.audio_en };
        if wanted {
            reasons.push("audio_language_from_description".into());
        }
        lang.audio_it |= d.audio_it;
        lang.audio_en |= d.audio_en;
    }
    match tm {
        TitleMatch::None => no(&mut reasons, "title_mismatch"),
        TitleMatch::Partial => {
            reasons.push("title_partial_match".into());
            auto = false;
        }
        TitleMatch::Exact => {}
    }
    let mut covers = Vec::new();
    let partial = p.episodes.is_some() || p.ongoing;
    match title.kind {
        Kind::Movie => {
            if p.seasons.is_some() || p.episodes.is_some() {
                no(&mut reasons, "tv_release");
            }
            match (title.year, p.years.is_empty()) {
                (_, true) => {
                    reasons.push("year_missing".into());
                    auto = false;
                }
                (Some(y), false) if !p.years.iter().any(|ry| ry.abs_diff(y) <= 1) => {
                    no(&mut reasons, "year_mismatch")
                }
                _ => {}
            }
        }
        Kind::Tv => {
            let all: Vec<u16> = title.seasons.iter().map(|s| s.number).collect();
            covers = match p.seasons {
                Some((a, b)) => all.iter().copied().filter(|s| (a..=b).contains(s)).collect(),
                None if p.complete => all.clone(),
                None => Vec::new(),
            };
            if covers.is_empty() {
                no(&mut reasons, "season_unknown");
            } else if !covers.iter().any(|s| requested.contains(s)) {
                no(&mut reasons, "season_not_requested");
            }
            let first = title.year.unwrap_or(1900);
            let last = title.end_year.unwrap_or(2100).max(first);
            if !p.years.is_empty() && !p.years.iter().any(|y| (first.saturating_sub(1)..=last + 1).contains(y)) {
                no(&mut reasons, "year_mismatch");
            }
            if p.episodes.is_some_and(|(a, b)| a == b) {
                no(&mut reasons, "single_episode");
            } else if partial {
                reasons.push("partial_season".into());
            }
        }
    }
    match resolution {
        None => no(&mut reasons, "resolution_unknown"),
        Some(res) if res < policy.min_resolution => no(&mut reasons, "below_min_resolution"),
        _ => {}
    }
    if p.low_quality {
        no(&mut reasons, "low_quality_source");
    }
    if p.disc {
        no(&mut reasons, "disc_image");
    }
    if p.three_d {
        no(&mut reasons, "three_d");
    }
    if p.source == Some(Source::Remux) && p.dv && resolution == Some(2160) && !policy.allow_dv_profile7 {
        no(&mut reasons, "dv_profile7_risk");
    }
    // MULTI alone never proves the requested language: listed, not automatic.
    let lang_rank = if language == "it" {
        if lang.audio_it {
            1
        } else if lang.multi {
            reasons.push("language_multi_unverified".into());
            auto = false;
            0
        } else {
            if lang.sub_it {
                reasons.push("italian_subtitles_only".into());
            }
            no(&mut reasons, "italian_audio_not_indicated");
            0
        }
    } else if lang.audio_en || (lang.sub_it && !lang.audio_it) {
        1
    } else if lang.multi {
        reasons.push("language_multi_unverified".into());
        auto = false;
        0
    } else {
        no(&mut reasons, "english_audio_not_indicated");
        0
    };
    if r.seeders < policy.min_seeders {
        no(&mut reasons, "no_seeders");
    }
    let per_season = if covers.is_empty() {
        r.size_bytes
    } else {
        r.size_bytes / covers.len() as u64
    };
    match title.kind {
        Kind::Movie => {
            if r.size_bytes > policy.max_movie_bytes {
                no(&mut reasons, "too_large");
            }
            let min = if resolution == Some(2160) { 3 * GIB } else { GIB * 7 / 10 };
            if r.size_bytes < min {
                no(&mut reasons, "suspiciously_small");
            }
        }
        Kind::Tv => {
            if r.size_bytes > policy.max_season_bytes.saturating_mul(requested.len().max(1) as u64) {
                no(&mut reasons, "too_large");
            }
        }
    }
    let coverage = covers.iter().filter(|s| requested.contains(s)).count().min(255) as u8;
    Candidate {
        release_id: r.id.clone(),
        name: r.name.clone(),
        size_bytes: r.size_bytes,
        seeders: r.seeders,
        freeleech_percent: r.freeleech_percent,
        resolution,
        source: p.source,
        hdr: p.hdr || p.dv,
        dv: p.dv,
        title_match: tm,
        covers,
        partial,
        auto: eligible && auto,
        eligible,
        reasons,
        // Highest quality first, but within a resolution prefer releases
        // likely to finish; size is the best available proxy for bitrate.
        score: (
            resolution.unwrap_or(0),
            if partial { 1 } else { 2 },
            u8::from(r.seeders >= HEALTHY_SEEDERS),
            source_rank(p.source),
            u8::from(p.hdr || p.dv),
            lang_rank,
            coverage,
            r.freeleech_percent,
            per_season,
            r.seeders,
        ),
    }
}

/// Best first: automatic candidates, then eligible ones, then the rest.
pub fn rank(c: &mut [Candidate]) {
    c.sort_by(|a, b| {
        (b.auto, b.eligible, b.score)
            .cmp(&(a.auto, a.eligible, a.score))
            .then_with(|| a.release_id.cmp(&b.release_id))
    });
}

#[derive(Debug, Serialize)]
pub struct TvPlan {
    /// release_id -> requested seasons it will provide.
    pub groups: BTreeMap<String, Vec<u16>>,
    pub unavailable: Vec<u16>,
}
/// For each requested season pick the best automatic candidate containing
/// it; seasons sharing a release become one job.
pub fn plan_tv(ranked: &[Candidate], requested: &[u16]) -> TvPlan {
    let mut groups: BTreeMap<String, Vec<u16>> = BTreeMap::new();
    let mut unavailable = Vec::new();
    for s in requested {
        let best = |partial: bool| {
            ranked
                .iter()
                .filter(|c| c.auto && c.partial == partial && c.covers.contains(s))
                .max_by(|a, b| a.score.cmp(&b.score).then_with(|| b.release_id.cmp(&a.release_id)))
        };
        // A complete season always beats a partial one, whatever its quality.
        match best(false).or_else(|| best(true)) {
            Some(c) => groups.entry(c.release_id.clone()).or_default().push(*s),
            None => unavailable.push(*s),
        }
    }
    TvPlan { groups, unavailable }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdb::Season;
    fn movie() -> Title {
        Title {
            id: "tmdb:movie:98".into(),
            kind: Kind::Movie,
            tmdb_id: 98,
            title: "Il gladiatore".into(),
            original_title: "Gladiator".into(),
            year: Some(2000),
            overview: String::new(),
            popularity: 50.,
            seasons: vec![],
            end_year: None,
        }
    }
    fn show() -> Title {
        Title {
            id: "tmdb:tv:1396".into(),
            kind: Kind::Tv,
            tmdb_id: 1396,
            title: "Breaking Bad".into(),
            original_title: "Breaking Bad".into(),
            year: Some(2008),
            overview: String::new(),
            popularity: 50.,
            seasons: (1..=5).map(|n| Season { number: n, episodes: 8 }).collect(),
            end_year: Some(2013),
        }
    }
    fn rel(id: &str, name: &str, gib: u64, seeders: u64) -> Release {
        Release {
            id: format!("shareisland:{id}"),
            tracker: "shareisland".into(),
            name: name.into(),
            size_bytes: gib * GIB,
            seeders,
            leechers: 0,
            tmdb_id: None,
            freeleech_percent: 0,
            audio_it: false,
            audio_en: false,
            category: None,
            implied_resolution: None,
        }
    }
    fn eval_all(t: &Title, lang: &str, req: &[u16], rs: &[Release]) -> Vec<Candidate> {
        let mut v: Vec<_> = rs.iter().map(|r| evaluate(&Policy::default(), t, lang, req, r)).collect();
        rank(&mut v);
        v
    }
    #[test]
    fn prefers_freeleech_at_equal_quality_and_rejects_mismatched_ids() {
        let t = movie();
        let mut r = rel("1", "Il gladiatore 2000 ITA 1080p BluRay", 5, 6);
        r.category = Some(1);
        r.tmdb_id = Some(98);
        assert!(r.matches(&t));
        assert!(!r.matches(&show()));
        let mut free = r.clone();
        free.id = "shareisland:2".into();
        free.freeleech_percent = 100;
        assert_eq!(eval_all(&t, "it", &[], &[r.clone(), free])[0].release_id, "shareisland:2");
        r.tmdb_id = Some(99);
        assert!(!r.matches(&t));
    }
    #[test]
    fn prefers_highest_quality_italian_release() {
        let rs = [
            rel("a", "Il Gladiatore (2000) 1080p BluRay x264 ITA ENG", 12, 40),
            rel("b", "Il Gladiatore (2000) 2160p WEB-DL HDR ITA ENG", 18, 4),
            rel("c", "Il Gladiatore (2000) 2160p UHD BDRemux HDR DV ITA ENG", 70, 9),
            rel("d", "Gladiator 2000 2160p BluRay x265 HDR ENG SUB ITA", 25, 30),
            rel("e", "Il Gladiatore II (2024) 2160p WEB-DL ITA", 20, 90),
            rel("f", "Il Gladiatore (2000) 720p ITA", 4, 90),
            rel("g", "Il Gladiatore 2000 iTALiAN MD TS", 2, 90),
        ];
        let c = eval_all(&movie(), "it", &[], &rs);
        assert_eq!(c[0].release_id, "shareisland:b", "{c:#?}");
        // Same resolution: a healthy, bigger encode beats a smaller one; a
        // 1-seeder release only wins when nothing healthy exists.
        let enc = [
            rel("s", "Il Gladiatore (2000) 2160p H265 HDR10 ITA ENG", 5, 15),
            rel("l", "Il Gladiatore (2000) 2160p H265 HDR10 DV ITA ENG", 9, 8),
            rel("x", "Il Gladiatore (2000) 2160p HDR ITA ENG", 58, 1),
        ];
        let ranked = eval_all(&movie(), "it", &[], &enc);
        assert_eq!(ranked.iter().map(|x| x.release_id.as_str()).collect::<Vec<_>>(), ["shareisland:l", "shareisland:s", "shareisland:x"]);
        let by = |id: &str| c.iter().find(|x| x.release_id == id).unwrap();
        assert!(by("shareisland:c").reasons.contains(&"dv_profile7_risk".to_string()));
        assert!(by("shareisland:d").reasons.contains(&"italian_audio_not_indicated".to_string()));
        assert!(by("shareisland:e").reasons.contains(&"year_mismatch".to_string()));
        assert!(by("shareisland:f").reasons.contains(&"below_min_resolution".to_string()));
        assert!(!by("shareisland:g").eligible);
        // English request: the ENG + Sub ITA release becomes eligible.
        let c = eval_all(&movie(), "en", &[], &rs);
        assert!(c.iter().find(|x| x.release_id == "shareisland:d").unwrap().auto);
    }
    #[test]
    fn remux_wins_when_dolby_vision_profile7_is_allowed() {
        let p = Policy { allow_dv_profile7: true, ..Default::default() };
        let rs = [
            rel("b", "Il Gladiatore (2000) 2160p WEB-DL HDR ITA ENG", 18, 4),
            rel("c", "Il Gladiatore (2000) 2160p UHD BDRemux HDR DV ITA ENG", 70, 9),
        ];
        let mut c: Vec<_> = rs.iter().map(|r| evaluate(&p, &movie(), "it", &[], r)).collect();
        rank(&mut c);
        assert_eq!(c[0].release_id, "shareisland:c");
    }
    #[test]
    fn partial_titles_and_missing_years_are_never_automatic() {
        let rs = [
            rel("a", "Il Gladiatore Versione Pirata 2160p WEB-DL ITA", 15, 10),
            rel("b", "Il Gladiatore 2160p WEB-DL ITA", 15, 10),
        ];
        let c = eval_all(&movie(), "it", &[], &rs);
        assert!(c.iter().all(|x| x.eligible && !x.auto), "{c:#?}");
    }
    #[test]
    fn description_evidence_unlocks_language_only_rejections() {
        let mut t = show();
        t.title = "Chernobyl".into();
        t.original_title = "Chernobyl".into();
        t.seasons = vec![Season { number: 1, episodes: 5 }];
        t.year = Some(2019);
        t.end_year = Some(2019);
        let uhd = rel("uhd", "Chernobyl S01 2160p UHD BluRay x265 10bit HDR MeM", 30, 5);
        let p = Policy::default();
        let bare = evaluate(&p, &t, "it", &[1], &uhd);
        assert!(!bare.eligible && needs_language_evidence(&bare), "{bare:?}");
        let it = release::Languages { audio_it: true, audio_en: true, ..Default::default() };
        let x = evaluate_with(&p, &t, "it", &[1], &uhd, Some(it));
        assert!(x.eligible && x.auto, "{x:?}");
        assert_eq!(x.reasons, vec!["audio_language_from_description"]);
        assert!(!needs_language_evidence(&x));
        let fhd = rel("fhd", "Chernobyl S01 (2019) 1080p H265 ITA ENG", 8, 7);
        let mut c = vec![x, evaluate(&p, &t, "it", &[1], &fhd)];
        rank(&mut c);
        assert_eq!(c[0].release_id, "shareisland:uhd");
        // English-only description: still blocked; other failures never qualify.
        let en = release::Languages { audio_en: true, ..Default::default() };
        assert!(!evaluate_with(&p, &t, "it", &[1], &uhd, Some(en)).eligible);
        let sd = rel("sd", "Chernobyl S01 720p WEB", 3, 5);
        assert!(!needs_language_evidence(&evaluate(&p, &t, "it", &[1], &sd)));
    }
    #[test]
    fn plans_seasons_and_groups_packs() {
        let rs = [
            rel("s1", "Breaking Bad S01 1080p BluRay ITA ENG", 20, 5),
            rel("all", "Breaking Bad Serie Completa S01-S05 2160p WEB-DL ITA ENG", 200, 8),
            rel("s5p", "Breaking Bad S05E01-04 2160p WEB-DL ITA", 30, 8),
            rel("ep", "Breaking Bad 5x01 2160p WEB-DL ITA", 5, 8),
        ];
        let c = eval_all(&show(), "it", &[1, 2, 5], &rs);
        let plan = plan_tv(&c, &[1, 2, 5]);
        assert_eq!(plan.groups.get("shareisland:all"), Some(&vec![1, 2, 5]), "{plan:?}");
        assert!(plan.unavailable.is_empty());
        let ep = c.iter().find(|x| x.release_id == "shareisland:ep").unwrap();
        assert!(ep.reasons.contains(&"single_episode".to_string()));
        // A 2160p partial pack never beats a complete 1080p season.
        let s5 = [
            rel("p", "Breaking Bad S05E01-04 2160p WEB-DL ITA", 30, 8),
            rel("f", "Breaking Bad S05 1080p BluRay ITA", 30, 8),
            rel("old", "Breaking Bad (1978) S05 2160p WEB-DL ITA", 30, 8),
        ];
        let c = eval_all(&show(), "it", &[5], &s5);
        assert_eq!(plan_tv(&c, &[5]).groups.get("shareisland:f"), Some(&vec![5]));
        assert!(c.iter().find(|x| x.release_id == "shareisland:old").unwrap().reasons.contains(&"year_mismatch".to_string()));
        let multi = [rel("m", "Breaking Bad S01 2160p WEB-DL MULTI", 30, 8)];
        let c = eval_all(&show(), "it", &[1], &multi);
        assert!(c[0].eligible && !c[0].auto);
        let only_s1 = [rel("s1", "Breaking Bad S01 1080p BluRay ITA ENG", 20, 5)];
        let c = eval_all(&show(), "it", &[1, 2], &only_s1);
        let plan = plan_tv(&c, &[1, 2]);
        assert_eq!(plan.unavailable, vec![2]);
    }
}
