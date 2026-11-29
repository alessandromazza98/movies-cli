//! Background state machine. Every step is idempotent and restart-safe:
//! queued → adding → downloading → verifying → importing → publishing → ready.
use crate::{
    config::Config,
    db::{Db, Job},
    error::{Error, Result},
    jellyfin, media,
    qbit::Qb,
    release,
    tmdb::Kind,
    torrent,
    trackers::{self, Release},
};
use fs2::FileExt;
use lettre::Transport;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_TRANSIENT_FAILURES: u32 = 8;
const PUBLISH_TIMEOUT_SECS: i64 = 1800;
const REFRESH_EVERY_SECS: i64 = 300;
const METADATA_TIMEOUT_SECS: i64 = 6 * 3600;

pub fn lock(c: &Config) -> Result<fs::File> {
    c.init_dirs()?;
    let f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(c.state_dir.join("worker.lock"))?;
    f.try_lock_exclusive().map_err(|_| Error::conflict("Another worker holds the worker lock"))?;
    Ok(f)
}
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}
fn plan_release(j: &Job) -> Result<Release> {
    serde_json::from_value(j.plan["release"].clone()).map_err(|_| Error::internal("Job plan has no release"))
}
fn hash(j: &Job) -> Result<&str> {
    j.torrent_hash.as_deref().ok_or_else(|| Error::internal("Job is missing its torrent hash"))
}
/// The only season a single-season release can contain, for episode mapping.
fn season_hint(r: &Release) -> Option<u16> {
    match release::parse(&r.name).seasons {
        Some((a, b)) if a == b => Some(a),
        _ => None,
    }
}
fn warn(plan: &mut Value, w: &str) {
    if let Some(a) = plan["warnings"].as_array_mut() {
        if !a.iter().any(|x| x == w) {
            a.push(json!(w));
        }
    } else {
        plan["warnings"] = json!([w]);
    }
}
fn move_to(db: &mut Db, j: &Job, to: &str, plan: Option<&Value>) -> Result<()> {
    if !db.transition(&j.id, &j.state, to, None, plan)? {
        eprintln!("{}", json!({"event":"transition_skipped","job_id":j.id,"from":j.state,"to":to}));
    }
    Ok(())
}
fn torrent_path(c: &Config, j: &Job) -> PathBuf {
    c.state_dir.join("torrents").join(format!("{}.torrent", j.id))
}
fn save_torrent(path: &std::path::Path, data: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().expect("torrents dir"))?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::File::open(&tmp)?.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}
/// The job's .torrent, fetched once, verified against the listing and kept.
fn stored_torrent(c: &Config, j: &Job, r: &Release) -> Result<Vec<u8>> {
    let path = torrent_path(c, j);
    if path.exists() {
        return Ok(fs::read(&path)?);
    }
    let data = trackers::torrent(c, r)?;
    let h = torrent::info_hash(&data)?;
    if r.info_hash.as_deref().is_some_and(|expected| expected != h) {
        return Err(Error::rejected("torrent_mismatch", "Downloaded .torrent does not match the tracker listing's info hash"));
    }
    save_torrent(&path, &data)?;
    Ok(data)
}
/// The owner chose this release with `select --force`: size and quality
/// findings are warnings. Integrity, path safety and free space still apply.
fn forced(j: &Job) -> bool {
    j.plan["forced"] == true
}
/// Files to download for the job's current seasons, within the size cap.
fn selection(c: &Config, j: &Job, r: &Release, data: &[u8]) -> Result<(String, media::Selection)> {
    let h = torrent::info_hash(data)?;
    let sel = media::select_files(&torrent::files(data)?, j.kind, &j.seasons, season_hint(r))?;
    let cap = match j.kind {
        Kind::Movie => c.policy.max_movie_bytes,
        Kind::Tv => c.policy.max_season_bytes.saturating_mul(j.seasons.len().max(1) as u64),
    };
    if sel.bytes > cap && !forced(j) {
        return Err(Error::rejected("too_large", format!("Selected files total {} GiB, above the {} GiB limit", sel.bytes >> 30, cap >> 30)));
    }
    Ok((h, sel))
}
fn ensure_space(c: &Config, qb: &Qb, h: &str, bytes: u64) -> Result<()> {
    let free = fs2::available_space(&c.qbittorrent.local_dir)?;
    let pending = qb.pending_bytes(h)?;
    let need = bytes + pending + c.policy.min_free_bytes;
    if free < need {
        return Err(Error::new(
            "insufficient_space",
            format!(
                "Needs {} GiB (this download {} GiB + other downloads {} GiB + {} GiB reserve) but only {} GiB is free; delete watched titles, then retry",
                need >> 30, bytes >> 30, pending >> 30, c.policy.min_free_bytes >> 30, free >> 30
            ),
            7,
        ));
    }
    Ok(())
}
/// A cancel landed while this step had side effects in flight: undo them.
fn abandon(c: &Config, db: &Db, j: &Job, h: &str) -> Result<()> {
    if db.job(&j.id)?.state != "cancelled" {
        return Ok(());
    }
    let qb = Qb::connect(c)?;
    if let Some(info) = qb.info(h)? {
        qb.owned(&info, &j.id)?;
        qb.delete_with_files(h)?;
    }
    db.clear_hash(&j.id)?;
    eprintln!("{}", json!({"event":"cancelled_torrent_removed","job_id":j.id}));
    Ok(())
}

fn queued(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let r = plan_release(j)?;
    let qb = Qb::connect(c)?;
    qb.category(false)?;
    let mut plan = j.plan.clone();
    // Magnet-only listings: metadata (and the real file list) arrives from
    // the swarm in `adding`; until then the listing size is the estimate.
    let magnet = r.magnet.clone().filter(|_| !torrent_path(c, j).exists());
    let (h, bytes, data) = match &magnet {
        Some(_) => {
            let h = r.info_hash.clone().ok_or_else(|| Error::internal("Magnet release has no info hash"))?;
            if j.kind == Kind::Movie && r.size_bytes > c.policy.max_movie_bytes && !forced(j) {
                return Err(Error::rejected("too_large", "The listed size is above the movie limit"));
            }
            plan["metadata_wait_since"] = json!(now());
            (h, r.size_bytes, None)
        }
        None => {
            let data = stored_torrent(c, j, &r)?;
            let (h, sel) = selection(c, j, &r, &data)?;
            let bytes = sel.bytes;
            plan["selection"] = json!(sel);
            (h, bytes, Some(data))
        }
    };
    db.set_hash(&j.id, &h)?;
    match qb.info(&h)? {
        Some(existing) => qb.owned(&existing, &j.id)?,
        None => {
            ensure_space(c, &qb, &h, bytes)?;
            if db.job(&j.id)?.state != "queued" {
                return Ok(()); // Cancelled while this tick was busy elsewhere.
            }
            match (data, &magnet) {
                (Some(d), _) => qb.add_stopped(d, &j.id)?,
                (None, Some(m)) => qb.add_magnet(m, &j.id)?,
                (None, None) => return Err(Error::internal("No torrent source")),
            }
        }
    }
    if !db.transition(&j.id, "queued", "adding", None, Some(&plan))? {
        abandon(c, db, j, &h)?;
    }
    Ok(())
}

/// Select files by path (never by position: qBittorrent hides padding
/// files), enable them, skip everything else, then start. Also re-run when a
/// season-pack job is extended to more seasons.
fn adding(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let h = hash(j)?;
    let r = plan_release(j)?;
    let qb = Qb::connect(c)?;
    let info = qb.info(h)?.ok_or_else(|| Error::dependency("qBittorrent has not listed the added torrent yet"))?;
    qb.owned(&info, &j.id)?;
    let path = torrent_path(c, j);
    if !path.exists() {
        if info["state"].as_str().is_some_and(|s| s.contains("metaDL")) {
            let since = j.plan["metadata_wait_since"].as_i64().unwrap_or_else(now);
            if now() - since > METADATA_TIMEOUT_SECS {
                let e = Error::new(
                    "metadata_unavailable",
                    format!("No peer delivered the torrent metadata in {} hours; retry to keep waiting or select another release", METADATA_TIMEOUT_SECS / 3600),
                    4,
                );
                db.transition(&j.id, "adding", "stalled", Some(&e), None)?;
            }
            return Ok(());
        }
        let data = qb.export(h)?;
        if torrent::info_hash(&data)? != h {
            return Err(Error::rejected("torrent_mismatch", "Exported metadata does not match the listed info hash"));
        }
        save_torrent(&path, &data)?;
    }
    let data = fs::read(&path)?;
    let (_, sel) = selection(c, j, &r, &data)?;
    let files = qb.files(h)?;
    if files.is_empty() {
        return Err(Error::dependency("qBittorrent file list is not ready yet"));
    }
    let before = j.plan["selection"]["bytes"].as_u64().unwrap_or(sel.bytes);
    if sel.bytes > before {
        ensure_space(c, &qb, h, sel.bytes - before)?;
    }
    let wanted: BTreeSet<&str> = sel.wanted.iter().map(String::as_str).collect();
    let (mut on, mut off) = (Vec::new(), Vec::new());
    for f in &files {
        let (Some(i), Some(name)) = (f["index"].as_u64(), f["name"].as_str()) else {
            return Err(Error::upstream("qBittorrent file entry lacks index or name"));
        };
        if wanted.contains(name) { on.push(i) } else { off.push(i) }
    }
    if on.len() != wanted.len() {
        return Err(Error::upstream(format!(
            "qBittorrent lists {} of the {} selected files by name; the torrent layout differs from its metainfo",
            on.len(),
            wanted.len()
        )));
    }
    qb.priority(h, &off, 0)?;
    qb.priority(h, &on, 1)?;
    qb.start(h)?;
    db.touch_progress(&j.id)?;
    let mut plan = j.plan.clone();
    plan["selection"] = json!(sel);
    if !db.transition(&j.id, "adding", "downloading", None, Some(&plan))? {
        abandon(c, db, j, h)?;
    }
    Ok(())
}

fn downloading(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let h = hash(j)?;
    let qb = Qb::connect(c)?;
    let info = qb.info(h)?.ok_or_else(|| Error::new("torrent_missing", "The torrent was removed from qBittorrent; retry re-adds it", 5))?;
    qb.owned(&info, &j.id)?;
    let state = info["state"].as_str().unwrap_or("unknown").to_string();
    if matches!(state.as_str(), "error" | "missingFiles") {
        return Err(Error::new("client_error", format!("qBittorrent reports state {state}"), 4));
    }
    let size = info["size"].as_u64().unwrap_or(0);
    let left = info["amount_left"].as_u64().unwrap_or(u64::MAX);
    let progress = info["progress"].as_f64().unwrap_or(0.);
    let done = size.saturating_sub(left.min(size));
    db.progress(&j.id, progress, info["eta"].as_i64().filter(|e| *e < 8_640_000), &state, done, done > j.done_bytes)?;
    let busy = state.starts_with("checking") || state == "moving" || state.contains("metaDL") || state == "allocating";
    if left == 0 && progress >= 0.9999 && size > 0 && !busy {
        return move_to(db, j, "verifying", None);
    }
    let idle = now() - j.last_progress_at;
    if done <= j.done_bytes && idle > c.policy.stall_hours as i64 * 3600 {
        let e = Error::new(
            "download_stalled",
            format!(
                "No progress for {} hours ({:.0}% done, client state {state}, {} seeds visible); retry to keep waiting or select another release",
                idle / 3600,
                progress * 100.,
                info["num_seeds"].as_u64().unwrap_or(0)
            ),
            4,
        );
        db.transition(&j.id, "downloading", "stalled", Some(&e), None)?;
    }
    Ok(())
}

fn verifying(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let h = hash(j)?;
    let r = plan_release(j)?;
    let qb = Qb::connect(c)?;
    let files = qb.files(h)?;
    let root = c.local_job_dir(&j.id);
    let mut videos: Vec<(String, u64, PathBuf)> = Vec::new();
    let mut subs: Vec<(String, PathBuf)> = Vec::new();
    for f in files.iter().filter(|f| f["priority"].as_u64().unwrap_or(0) > 0) {
        let name = f["name"].as_str().ok_or_else(|| Error::upstream("qBittorrent file entry has no name"))?.to_string();
        if f["progress"].as_f64().unwrap_or(0.) < 0.9999 {
            return Err(Error::dependency("A selected file is not complete yet"));
        }
        let path = media::contained(&root, &name)?;
        match media::kind(&name) {
            media::FileKind::Video => videos.push((name, f["size"].as_u64().unwrap_or(0), path)),
            media::FileKind::Subtitle => subs.push((name, path)),
            media::FileKind::Other => {}
        }
    }
    let p = release::parse(&r.name);
    let tmdb_id = j.plan["tmdb_id"].as_u64().ok_or_else(|| Error::internal("Job plan has no TMDB ID"))?;
    let folder = media::title_folder(&j.title, j.year, tmdb_id);
    let mut plan = j.plan.clone();
    let mut imports: Vec<Value> = Vec::new();
    let mut probes = Vec::new();
    let mut check = |path: &PathBuf, plan: &mut Value| -> Result<u16> {
        let probe = media::probe(path)?;
        for w in media::verify(&probe, c.policy.min_resolution, &j.language, c.policy.allow_dv_profile7, forced(j))? {
            warn(plan, &w);
        }
        let class = media::resolution_class(&probe);
        if p.resolution.is_some_and(|listed| listed > class) {
            warn(plan, "resolution_lower_than_listed");
        }
        probes.push(json!(probe));
        Ok(class)
    };
    match j.kind {
        Kind::Movie => {
            videos.sort_by_key(|v| std::cmp::Reverse(v.1));
            let (name, _, path) = videos.first().ok_or_else(|| Error::rejected("no_video_files", "No completed video file"))?;
            let class = check(path, &mut plan)?;
            let label = format!("{class}p {}", p.source.map_or("", |s| s.label())).trim().to_string();
            let ext = media::ext(name).unwrap_or_else(|| "mkv".into());
            let dir = c.library.movies_dir.join(&folder);
            let file = media::movie_file(&folder, &label, &ext);
            let stem = file.trim_end_matches(&format!(".{ext}")).to_string();
            imports.push(json!({"src": path, "dest": dir.join(&file)}));
            let mut used = BTreeSet::new();
            for (sname, spath) in &subs {
                let sext = media::ext(sname).unwrap_or_default();
                let tags = media::subtitle_tags(sname);
                let mut n = 0;
                let mut dest = format!("{stem}{tags}.{sext}");
                while !used.insert(dest.clone()) {
                    n += 1;
                    dest = format!("{stem}{tags}.{n}.{sext}");
                }
                imports.push(json!({"src": spath, "dest": dir.join(dest)}));
            }
        }
        Kind::Tv => {
            let hint = season_hint(&r);
            let mut episodes: BTreeMap<(u16, u16), (u16, u64, String, PathBuf)> = BTreeMap::new();
            for (name, size, path) in &videos {
                let Some((s, a, b)) = media::episode_of(name, hint).filter(|(s, _, _)| j.seasons.contains(s)) else {
                    warn(&mut plan, "unmapped_video_files");
                    continue;
                };
                if episodes.get(&(s, a)).is_some_and(|e| e.1 >= *size) {
                    warn(&mut plan, "duplicate_episode_files");
                    continue;
                }
                episodes.insert((s, a), (b, *size, name.clone(), path.clone()));
            }
            if episodes.is_empty() {
                return Err(Error::new("no_episodes_mapped", "No video file could be mapped to a requested episode", 5));
            }
            if episodes.len() > 300 {
                return Err(Error::rejected("too_many_files", "More than 300 episodes in one job"));
            }
            let series = c.library.tv_dir.join(&folder);
            let mut have = BTreeSet::new();
            for ((s, a), (b, _, name, path)) in &episodes {
                check(path, &mut plan)?;
                let ext = media::ext(name).unwrap_or_else(|| "mkv".into());
                let file = media::episode_file(&j.title, j.year, *s, *a, *b, &ext);
                let dir = series.join(format!("Season {s:02}"));
                let stem = file.trim_end_matches(&format!(".{ext}")).to_string();
                imports.push(json!({"src": path, "dest": dir.join(&file)}));
                let mut used = BTreeSet::new();
                for (sname, spath) in &subs {
                    if media::episode_of(sname, hint).is_some_and(|(ss, sa, _)| ss == *s && sa == *a) {
                        let sext = media::ext(sname).unwrap_or_default();
                        let tags = media::subtitle_tags(sname);
                        let mut n = 0;
                        let mut dest = format!("{stem}{tags}.{sext}");
                        while !used.insert(dest.clone()) {
                            n += 1;
                            dest = format!("{stem}{tags}.{n}.{sext}");
                        }
                        imports.push(json!({"src": spath, "dest": dir.join(dest)}));
                    }
                }
                have.extend((*a..=*b).map(|e| (*s, e)));
            }
            let missing: Vec<String> = plan["expected"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|x| {
                    let s = x["season"].as_u64().unwrap_or(0) as u16;
                    (1..=x["episodes"].as_u64().unwrap_or(0) as u16).map(move |e| (s, e))
                })
                .filter(|k| !have.contains(k))
                .map(|(s, e)| format!("S{s:02}E{e:02}"))
                .collect();
            if !missing.is_empty() {
                warn(&mut plan, "missing_episodes");
            }
            plan["missing_episodes"] = json!(missing);
        }
    }
    plan["folder"] = json!(folder);
    plan["imports"] = json!(imports);
    plan["probes"] = json!(probes);
    move_to(db, j, "importing", Some(&plan))
}

fn importing(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let mut plan = j.plan.clone();
    // Recorded before the first link, so cancel can never orphan library files.
    plan["import_started"] = json!(true);
    db.set_plan(&j.id, &plan)?;
    for i in plan["imports"].as_array().cloned().unwrap_or_default() {
        let (Some(src), Some(dest)) = (i["src"].as_str(), i["dest"].as_str()) else {
            return Err(Error::internal("Malformed import plan"));
        };
        let dest = PathBuf::from(dest);
        let lib = if j.kind == Kind::Movie { &c.library.movies_dir } else { &c.library.tv_dir };
        if !dest.starts_with(lib) {
            return Err(Error::internal("Import destination outside the library"));
        }
        match media::link(&PathBuf::from(src), &dest) {
            // Another release already supplied this episode: keep it.
            Err(e) if e.code == "destination_exists" && j.kind == Kind::Tv => warn(&mut plan, "episode_already_in_library"),
            r => {
                r?;
            }
        }
    }
    plan["imported"] = json!(true);
    plan["publish_started_at"] = json!(now());
    plan["last_refresh_at"] = json!(now());
    db.set_plan(&j.id, &plan)?;
    jellyfin::refresh(c)?;
    move_to(db, j, "publishing", Some(&plan))
}

fn publishing(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    let folder = j.plan["folder"].as_str().ok_or_else(|| Error::internal("Job plan has no folder"))?;
    let lib = if j.kind == Kind::Movie { &c.library.movies_dir } else { &c.library.tv_dir };
    let videos: Vec<String> = j.plan["imports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["dest"].as_str())
        .filter(|d| media::kind(d) == media::FileKind::Video)
        .filter_map(|d| Some(format!("/{}", std::path::Path::new(d).strip_prefix(lib).ok()?.to_str()?)))
        .collect();
    let mut plan = j.plan.clone();
    if let Some((item, paths)) = jellyfin::find(c, j.kind, folder)?
        && (j.kind == Kind::Movie || videos.iter().all(|v| paths.iter().any(|p| p.ends_with(v))))
    {
        plan["jellyfin"] = json!({"item_id": item, "indexed_files": paths.len()});
        return move_to(db, j, "ready", Some(&plan));
    }
    let started = j.plan["publish_started_at"].as_i64().unwrap_or(0);
    if now() - started > PUBLISH_TIMEOUT_SECS {
        let e = Error::new(
            "jellyfin_not_visible",
            "Files are in the library but Jellyfin has not indexed them after 30 minutes; check Jellyfin, then retry",
            4,
        );
        db.transition(&j.id, "publishing", "needs_attention", Some(&e), None)?;
    } else if now() - j.plan["last_refresh_at"].as_i64().unwrap_or(0) > REFRESH_EVERY_SECS {
        jellyfin::refresh(c)?;
        plan["last_refresh_at"] = json!(now());
        db.set_plan(&j.id, &plan)?;
    }
    Ok(())
}

fn step(c: &Config, db: &mut Db, j: &Job) -> Result<()> {
    match j.state.as_str() {
        "queued" => queued(c, db, j),
        "adding" => adding(c, db, j),
        "downloading" => downloading(c, db, j),
        "verifying" => verifying(c, db, j),
        "importing" => importing(c, db, j),
        "publishing" => publishing(c, db, j),
        _ => Ok(()),
    }
}

fn notify(c: &Config, db: &Db, events: &mut Vec<Value>) -> Result<()> {
    let Some(n) = &c.notify else { return Ok(()) };
    let pending = db.pending_notifications()?;
    if pending.is_empty() {
        return Ok(());
    }
    let transport = crate::notify::transport(n)?;
    for (id, job_id, state, attempts) in pending {
        let job = db.job(&job_id)?;
        let sent = crate::notify::message(n, id, &job, &state)
            .and_then(|m| transport.send(&m).map_err(|_| Error::dependency("SMTP send")));
        match sent {
            Ok(_) => db.notification_sent(id)?,
            Err(e) => {
                let gave_up = db.notification_failed(id, attempts, &e.code)?;
                events.push(json!({"event": if gave_up {"notification_failed"} else {"notification_retry"}, "job_id": job_id, "state": state, "attempt": attempts + 1, "error_code": e.code}));
            }
        }
    }
    Ok(())
}

pub fn tick(c: &Config, db: &mut Db) -> Result<Value> {
    let mut events = Vec::new();
    let mut due = Vec::new();
    for j in db.active()? {
        if db.due(&j.id)? {
            due.push(j);
        }
    }
    for j in due.into_iter().take(20) {
        match step(c, db, &j) {
            Ok(()) => db.clear_failure(&j.id)?,
            Err(e) => {
                let count = if e.retryable { db.failure(&j.id)? } else { 0 };
                let to = if e.exit == 6 {
                    "rejected"
                } else if e.retryable && count < MAX_TRANSIENT_FAILURES {
                    j.state.as_str()
                } else if e.code == "destination_exists" || e.code == "no_episodes_mapped" {
                    "needs_attention"
                } else {
                    "failed"
                };
                db.transition(&j.id, &j.state, to, Some(&e), None)?;
                events.push(json!({"event":"job_error","job_id":j.id,"state":j.state,"next_state":to,"error_code":e.code,"retryable":e.retryable,"consecutive_failures":count}));
            }
        }
        let after = db.job(&j.id)?;
        if after.state != j.state {
            events.push(json!({"event":"job_transition","job_id":j.id,"from":j.state,"to":after.state}));
        }
    }
    if let Err(e) = notify(c, db, &mut events) {
        events.push(json!({"event":"notification_error","error_code":e.code}));
    }
    Ok(json!({"events": events}))
}
