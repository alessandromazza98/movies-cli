use crate::{
    config::{Config, language},
    db::{Db, NewJob},
    error::{Error, Result},
    qbit::Qb,
    release,
    select::{self, Candidate},
    tmdb::{self, Kind, Title},
    trackers::{self, Release},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Read-only: identify titles on TMDB.
    Search { query: String, kind: Option<String>, year: Option<u16> },
    /// Read-only: ranked tracker releases for one title.
    Releases { title_id: String, seasons: Option<Vec<u16>>, language: Option<String> },
    /// Find the best release and start downloading it.
    Request {
        query: Option<String>,
        title_id: Option<String>,
        kind: Option<String>,
        year: Option<u16>,
        seasons: Option<Vec<u16>>,
        language: Option<String>,
        idempotency_key: String,
    },
    /// Download one specific eligible release. `force` is the owner's
    /// explicit choice: listing filters are skipped and the worker reports
    /// quality/language findings as warnings instead of rejecting.
    Select {
        release_id: String,
        title_id: String,
        seasons: Option<Vec<u16>>,
        language: Option<String>,
        idempotency_key: String,
        #[serde(default)]
        force: bool,
    },
    Jobs {},
    Status { job_id: String },
    Retry { job_id: String },
    Cancel { job_id: String },
}
impl Action {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Search { .. } => "search",
            Self::Releases { .. } => "releases",
            Self::Request { .. } => "request",
            Self::Select { .. } => "select",
            Self::Jobs {} => "jobs",
            Self::Status { .. } => "status",
            Self::Retry { .. } => "retry",
            Self::Cancel { .. } => "cancel",
        }
    }
}

fn title_json(t: &Title) -> Value {
    json!({
        "title_id": t.id, "kind": t.kind, "title": t.title, "original_title": t.original_title,
        "year": t.year, "overview": t.overview,
        "seasons": t.seasons.iter().map(|s| json!({"season": s.number, "episodes": s.episodes})).collect::<Vec<_>>(),
    })
}
fn candidate_json(c: &Candidate) -> Value {
    json!({
        "release_id": c.release_id, "name": c.name, "size_bytes": c.size_bytes, "seeders": c.seeders,
        "resolution": c.resolution, "source": c.source, "hdr": c.hdr, "dolby_vision": c.dv,
        "seasons": c.covers, "partial": c.partial, "eligible": c.eligible, "automatic": c.auto, "reasons": c.reasons,
    })
}
fn lang(c: &Config, l: Option<&str>) -> Result<String> {
    language(l.unwrap_or(&c.policy.default_language))
}
fn seasons_for(t: &Title, requested: Option<&[u16]>) -> Result<Vec<u16>> {
    match (t.kind, requested) {
        (Kind::Movie, Some(s)) if !s.is_empty() => Err(Error::invalid("seasons apply only to TV series")),
        (Kind::Movie, _) => Ok(Vec::new()),
        (Kind::Tv, None) => Ok(t.seasons.iter().map(|s| s.number).collect()),
        (Kind::Tv, Some(s)) => {
            let mut v: Vec<u16> = s.to_vec();
            v.sort_unstable();
            v.dedup();
            if v.is_empty() || v.len() > 60 || !v.iter().all(|n| t.seasons.iter().any(|s| s.number == *n)) {
                return Err(Error::invalid(format!(
                    "Unknown season; this series has seasons {}",
                    t.seasons.iter().map(|s| s.number.to_string()).collect::<Vec<_>>().join(",")
                )));
            }
            Ok(v)
        }
    }
}
fn ranked(c: &Config, db: &Db, t: &Title, language: &str, seasons: &[u16]) -> Result<(Vec<Candidate>, Vec<Release>, Value)> {
    let mut queries = vec![release::norm(&t.title)];
    let original = release::norm(&t.original_title);
    if !queries.contains(&original) && !original.is_empty() {
        queries.push(original);
    }
    let found = trackers::search(c, &queries)?;
    db.cache(&found.releases)?;
    let rejected = db.rejected_releases()?;
    let mut cands: Vec<Candidate> =
        found.releases.iter().map(|r| select::evaluate(&c.policy, t, language, seasons, r)).collect();
    select::rank(&mut cands);
    // The best few releases held back only by a name without language
    // evidence get their description read (bounded: each is one request).
    let to_check: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, x)| select::needs_language_evidence(x) && !rejected.contains(&x.release_id))
        .map(|(i, _)| i)
        .take(c.policy.description_checks as usize)
        .collect();
    for i in to_check {
        if let Some(r) = found.releases.iter().find(|r| r.id == cands[i].release_id) {
            cands[i] = described(c, t, language, seasons, r, cands[i].clone());
        }
    }
    for x in cands.iter_mut().filter(|x| rejected.contains(&x.release_id)) {
        x.eligible = false;
        x.auto = false;
        x.reasons.push("previously_rejected".into());
    }
    select::rank(&mut cands);
    Ok((cands, found.releases, json!(found.report)))
}
/// Re-evaluate with the listing's description as language evidence. A
/// failed read keeps the name-only verdict and says so in `reasons`; it
/// never fails the search.
fn described(c: &Config, t: &Title, language: &str, seasons: &[u16], r: &Release, cand: Candidate) -> Candidate {
    match trackers::description(c, r) {
        Ok(d) => {
            let mut x = select::evaluate_with(&c.policy, t, language, seasons, r, Some(release::description_languages(&d)));
            if select::needs_language_evidence(&x) {
                x.reasons.push("description_has_no_audio_language".into());
            }
            x
        }
        Err(e) => {
            eprintln!(
                "{}",
                json!({"event":"description_check_failed","level":"warning","release_id":r.id,"tracker":r.tracker,"error_code":e.code,"retryable":e.retryable})
            );
            let mut x = cand;
            x.reasons.push("description_unavailable".into());
            x
        }
    }
}
fn plan_for(t: &Title, release: &Release, seasons: &[u16]) -> Value {
    json!({
        "release": release,
        "tmdb_id": t.tmdb_id,
        "expected": t.seasons.iter().filter(|s| seasons.contains(&s.number))
            .map(|s| json!({"season": s.number, "episodes": s.episodes})).collect::<Vec<_>>(),
        "warnings": [],
    })
}
fn jobs_json(jobs: &[crate::db::Job]) -> Vec<Value> {
    jobs.iter().map(|j| j.public()).collect()
}

pub fn execute(c: &Config, action: Action, daily_limit: Option<u32>) -> Result<Value> {
    let mut db = Db::open(c)?;
    match action {
        Action::Search { query, kind, year } => {
            let kind = kind.as_deref().map(Kind::parse).transpose()?;
            let titles = tmdb::search(c, &query, kind, year)?;
            let suggested = tmdb::resolve(&titles, &query).map(|i| titles[i].id.clone());
            Ok(json!({"titles": titles.iter().take(10).map(title_json).collect::<Vec<_>>(), "suggested_title_id": suggested}))
        }
        Action::Releases { title_id, seasons, language } => {
            let t = tmdb::details(c, &title_id)?;
            let l = lang(c, language.as_deref())?;
            let s = seasons_for(&t, seasons.as_deref())?;
            let (cands, _, report) = ranked(c, &db, &t, &l, &s)?;
            Ok(json!({"title": title_json(&t), "language": l, "searches": report,
                "releases": cands.iter().take(25).map(candidate_json).collect::<Vec<_>>()}))
        }
        Action::Request { query, title_id, kind, year, seasons, language, idempotency_key } => {
            let payload = serde_json::to_string(&json!({"a":"request","q":query,"t":title_id,"k":kind,"y":year,"s":seasons,"l":language}))?;
            if let Some(jobs) = db.submission(&idempotency_key, &payload)? {
                return Ok(json!({"status": "existing", "jobs": jobs_json(&jobs)}));
            }
            let t = match (title_id, query) {
                (Some(id), _) => tmdb::details(c, &id)?,
                (None, Some(q)) => {
                    let kind = kind.as_deref().map(Kind::parse).transpose()?;
                    let titles = tmdb::search(c, &q, kind, year)?;
                    match tmdb::resolve(&titles, &q) {
                        Some(i) => tmdb::details(c, &titles[i].id)?,
                        None if titles.is_empty() => {
                            return Ok(json!({"status": "not_found", "reason": "No TMDB title matches this query; check spelling or try the original title"}));
                        }
                        None => {
                            return Ok(json!({"status": "clarification_required", "reason": "ambiguous_title",
                                "candidates": titles.iter().take(5).map(title_json).collect::<Vec<_>>()}));
                        }
                    }
                }
                (None, None) => return Err(Error::invalid("request needs query or title_id")),
            };
            let l = lang(c, language.as_deref())?;
            let wanted = seasons_for(&t, seasons.as_deref())?;
            let live = db.live_for_title(&t.id)?;
            // A finished season with missing episodes is not covered: it may
            // be requested again to fill the gaps.
            let covered: Vec<u16> = live
                .iter()
                .flat_map(|j| {
                    let gaps: Vec<u16> = j.plan["missing_episodes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|m| m.as_str()?.get(1..3)?.parse().ok())
                        .collect();
                    j.seasons.iter().copied().filter(move |s| !gaps.contains(s)).collect::<Vec<_>>()
                })
                .collect();
            let remaining: Vec<u16> = wanted.iter().copied().filter(|s| !covered.contains(s)).collect();
            if (t.kind == Kind::Movie && !live.is_empty()) || (t.kind == Kind::Tv && remaining.is_empty()) {
                return Ok(json!({"status": "existing", "title": title_json(&t), "jobs": jobs_json(&live)}));
            }
            let (cands, releases, report) = ranked(c, &db, &t, &l, &remaining)?;
            let by_id = |id: &str| releases.iter().find(|r| r.id == id).cloned();
            let mut groups: Vec<(Release, Vec<u16>)> = Vec::new();
            let mut unavailable = Vec::new();
            match t.kind {
                Kind::Movie => {
                    if let Some(best) = cands.iter().find(|x| x.auto).and_then(|x| by_id(&x.release_id)) {
                        groups.push((best, Vec::new()));
                    }
                }
                Kind::Tv => {
                    let plan = select::plan_tv(&cands, &remaining);
                    unavailable = plan.unavailable;
                    for (id, s) in plan.groups {
                        groups.push((by_id(&id).ok_or_else(|| Error::internal("planned release vanished"))?, s));
                    }
                }
            }
            if groups.is_empty() {
                let eligible: Vec<Value> = cands.iter().filter(|x| x.eligible).take(5).map(candidate_json).collect();
                let status = if eligible.is_empty() { "no_eligible_release" } else { "clarification_required" };
                return Ok(json!({
                    "status": status,
                    "reason": if eligible.is_empty() { "No release passes the quality, language and safety filters" } else { "Releases exist but none is a confident automatic match; choose one with select" },
                    "title": title_json(&t), "language": l, "searches": report,
                    "candidates": if eligible.is_empty() { cands.iter().take(5).map(candidate_json).collect() } else { eligible },
                }));
            }
            let new: Vec<NewJob> = groups
                .iter()
                .map(|(r, s)| NewJob { title_id: &t.id, kind: t.kind, title: &t.title, year: t.year, seasons: s.clone(), language: &l, release: r, plan: plan_for(&t, r, s) })
                .collect();
            let (jobs, changed) = db.create(&idempotency_key, &payload, new, daily_limit, c.policy.max_active_jobs)?;
            let chosen: Vec<Value> = groups
                .iter()
                .filter_map(|(r, _)| cands.iter().find(|x| x.release_id == r.id))
                .map(candidate_json)
                .collect();
            Ok(json!({"status": if changed { "queued" } else { "existing" }, "title": title_json(&t), "language": l, "jobs": jobs_json(&jobs),
                "selected": chosen, "unavailable_seasons": unavailable, "already_covered_seasons": covered}))
        }
        Action::Select { release_id, title_id, seasons, language, idempotency_key, force } => {
            let payload = serde_json::to_string(&json!({"a":"select","r":release_id,"t":title_id,"s":seasons,"l":language,"f":force}))?;
            if let Some(jobs) = db.submission(&idempotency_key, &payload)? {
                return Ok(json!({"status": "existing", "jobs": jobs_json(&jobs)}));
            }
            let t = tmdb::details(c, &title_id)?;
            let l = lang(c, language.as_deref())?;
            let r = db.release(&release_id)?;
            let all = seasons_for(&t, None)?;
            let mut cand = select::evaluate(&c.policy, &t, &l, &all, &r);
            if !force && select::needs_language_evidence(&cand) && c.policy.description_checks > 0 {
                cand = described(c, &t, &l, &all, &r, cand);
            }
            if !cand.eligible && !force {
                return Err(Error::new(
                    "release_not_eligible",
                    format!(
                        "Release fails hard filters: {}. If the owner has verified this release, repeat select with force: true",
                        cand.reasons.join(", ")
                    ),
                    5,
                ));
            }
            let s = match t.kind {
                Kind::Movie => Vec::new(),
                Kind::Tv => {
                    let want = seasons_for(&t, seasons.as_deref())?;
                    let s: Vec<u16> = want.iter().copied().filter(|n| cand.covers.contains(n)).collect();
                    match (s.is_empty(), force) {
                        (false, _) => s,
                        (true, false) => return Err(Error::invalid("The release does not contain the requested seasons")),
                        // Forced: the caller's explicit seasons win; else the
                        // seasons the name declares.
                        (true, true) if seasons.is_some() => want,
                        (true, true) if !cand.covers.is_empty() => cand.covers.clone(),
                        (true, true) => return Err(Error::invalid("The release name declares no season; repeat with explicit seasons")),
                    }
                }
            };
            let mut plan = plan_for(&t, &r, &s);
            if force {
                plan["forced"] = json!(true);
                plan["forced_over"] = json!(cand.reasons);
                eprintln!("{}", json!({"event":"forced_select","level":"warning","release_id":r.id,"title_id":t.id,"overridden":cand.reasons}));
            }
            let new = vec![NewJob { title_id: &t.id, kind: t.kind, title: &t.title, year: t.year, seasons: s.clone(), language: &l, release: &r, plan }];
            let (jobs, changed) = db.create(&idempotency_key, &payload, new, daily_limit, c.policy.max_active_jobs)?;
            Ok(json!({"status": if changed { "queued" } else { "existing" }, "title": title_json(&t), "jobs": jobs_json(&jobs), "selected": [candidate_json(&cand)]}))
        }
        Action::Jobs {} => Ok(json!({"jobs": jobs_json(&db.jobs()?)})),
        Action::Status { job_id } => {
            let j = db.job(&job_id)?;
            let mut v = j.public();
            v["result"]["notification"] = db.notification_status(&j.id)?;
            Ok(json!({"job": v}))
        }
        Action::Retry { job_id } => {
            let j = db.job(&job_id)?;
            let code = j.error.as_ref().and_then(|e| e["code"].as_str()).unwrap_or("");
            let mut plan = j.plan.clone();
            let next = match (j.state.as_str(), code) {
                ("failed", _) => "queued",
                ("stalled", "metadata_unavailable") => {
                    plan["metadata_wait_since"] = json!(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
                    "adding"
                }
                ("stalled", _) => "downloading",
                // Files are already in place: only wait for Jellyfin again.
                ("needs_attention", "jellyfin_not_visible") => {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    plan["publish_started_at"] = json!(now);
                    plan["last_refresh_at"] = json!(0);
                    "publishing"
                }
                ("needs_attention", _) => "verifying",
                _ => return Err(Error::conflict("Only failed, stalled or needs_attention jobs can be retried")),
            };
            if !db.transition(&j.id, &j.state, next, None, Some(&plan))? {
                return Err(Error::conflict("Job changed concurrently; read its status first"));
            }
            db.clear_failure(&j.id)?;
            let mut client = Value::Null;
            if next == "downloading" {
                db.touch_progress(&j.id)?;
                if let Some(h) = &j.torrent_hash {
                    client = match Qb::connect(c).and_then(|q| q.start(h).and_then(|_| q.reannounce(h))) {
                        Ok(()) => json!("restarted"),
                        Err(e) => json!({"restart_failed": e}),
                    };
                }
            }
            Ok(json!({"job": db.job(&j.id)?.public(), "client": client}))
        }
        Action::Cancel { job_id } => {
            let j = db.job(&job_id)?;
            let imported = j.plan["import_started"] == true || j.plan["imported"] == true;
            if imported || matches!(j.state.as_str(), "importing" | "publishing" | "ready" | "cancelled") {
                return Err(Error::conflict(
                    "This job already placed files in the library (or is cancelled); delete them on the server manually",
                ));
            }
            if !db.transition(&j.id, &j.state, "cancelled", None, None)? {
                return Err(Error::conflict("Job changed concurrently; read its status first"));
            }
            let cleanup = match &j.torrent_hash {
                None => json!("nothing_to_remove"),
                Some(h) => match Qb::connect(c).and_then(|q| match q.info(h)? {
                    Some(info) => q.owned(&info, &j.id).and_then(|_| q.delete_with_files(h)).map(|_| "torrent_and_files_removed"),
                    None => Ok("torrent_already_absent"),
                }) {
                    Ok(s) => {
                        // Frees the hash so the same release can be requested again.
                        db.clear_hash(&j.id)?;
                        json!(s)
                    }
                    Err(e) => json!({"failed": e, "action": "Remove the torrent manually in qBittorrent"}),
                },
            };
            Ok(json!({"job": db.job(&j.id)?.public(), "cleanup": cleanup}))
        }
    }
}
