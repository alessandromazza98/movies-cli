use crate::{
    config::Config,
    error::{Error, Result},
    tmdb::Kind,
    trackers::Release,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

/// States the worker advances. `stalled` waits for a retry or cancel.
pub const ACTIVE: &[&str] = &["queued", "adding", "downloading", "verifying", "importing", "publishing"];
/// States that wake Instinct with an email.
pub const NOTIFY: &[&str] = &["ready", "stalled", "rejected", "needs_attention", "failed"];
/// States that still own (or will own) a torrent and count as "in use".
const LIVE: &[&str] = &[
    "queued", "adding", "downloading", "verifying", "importing", "publishing", "stalled", "ready", "needs_attention",
];

pub struct Db(pub Connection);

/// SQL literal list from constant state names (never from input).
fn in_list(states: &[&str]) -> String {
    states.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(",")
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: String,
    pub title_id: String,
    pub kind: Kind,
    pub title: String,
    pub year: Option<u16>,
    pub seasons: Vec<u16>,
    pub language: String,
    pub release_id: String,
    pub release_name: String,
    pub size_bytes: u64,
    pub state: String,
    pub torrent_hash: Option<String>,
    pub progress: f64,
    pub eta_seconds: Option<i64>,
    pub client_state: Option<String>,
    pub error: Option<Value>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip)]
    pub plan: Value,
    #[serde(skip)]
    pub last_progress_at: i64,
    #[serde(skip)]
    pub done_bytes: u64,
}
impl Job {
    /// What callers see: the job plus a curated result, never raw paths.
    pub fn public(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        let p = &self.plan;
        v["result"] = json!({
            "library_folder": p["folder"],
            "warnings": p["warnings"].as_array().cloned().unwrap_or_default(),
            "missing_episodes": p["missing_episodes"],
            "partial": p["missing_episodes"].as_array().is_some_and(|a| !a.is_empty()),
            "jellyfin_item_id": p["jellyfin"]["item_id"],
            "notification": p["notification"],
        });
        v
    }
}

pub struct NewJob<'a> {
    pub title_id: &'a str,
    pub kind: Kind,
    pub title: &'a str,
    pub year: Option<u16>,
    pub seasons: Vec<u16>,
    pub language: &'a str,
    pub release: &'a Release,
    pub plan: Value,
}

const COLUMNS: &str = "id,title_id,kind,title,year,seasons,language,release_id,release_name,size_bytes,state,torrent_hash,progress,eta_seconds,client_state,error,created_at,updated_at,plan,last_progress_at,done_bytes";

fn row(r: &rusqlite::Row) -> rusqlite::Result<(Job, Option<String>, String, String, String)> {
    Ok((
        Job {
            id: r.get(0)?,
            title_id: r.get(1)?,
            kind: Kind::Movie,
            title: r.get(3)?,
            year: r.get(4)?,
            seasons: Vec::new(),
            language: r.get(6)?,
            release_id: r.get(7)?,
            release_name: r.get(8)?,
            size_bytes: r.get::<_, i64>(9)? as u64,
            state: r.get(10)?,
            torrent_hash: r.get(11)?,
            progress: r.get(12)?,
            eta_seconds: r.get(13)?,
            client_state: r.get(14)?,
            error: None,
            created_at: r.get(16)?,
            updated_at: r.get(17)?,
            plan: Value::Null,
            last_progress_at: r.get(19)?,
            done_bytes: r.get::<_, i64>(20)? as u64,
        },
        r.get(15)?,
        r.get(2)?,
        r.get(5)?,
        r.get(18)?,
    ))
}

impl Db {
    pub fn open(c: &Config) -> Result<Self> {
        c.init_dirs()?;
        let conn = Connection::open(c.state_dir.join("jobs.sqlite"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > 1 {
            return Err(Error::new("incompatible_database", "Job database was created by a newer CLI", 7));
        }
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS releases(id TEXT PRIMARY KEY, payload TEXT NOT NULL, cached_at INTEGER NOT NULL DEFAULT (unixepoch()));
            CREATE TABLE IF NOT EXISTS jobs(
              id TEXT PRIMARY KEY, title_id TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL, year INTEGER,
              seasons TEXT NOT NULL, language TEXT NOT NULL, release_id TEXT NOT NULL, release_name TEXT NOT NULL,
              size_bytes INTEGER NOT NULL, state TEXT NOT NULL, torrent_hash TEXT UNIQUE, progress REAL NOT NULL DEFAULT 0,
              eta_seconds INTEGER, client_state TEXT, error TEXT,
              created_at INTEGER NOT NULL DEFAULT (unixepoch()), updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
              plan TEXT NOT NULL, last_progress_at INTEGER NOT NULL DEFAULT (unixepoch()), done_bytes INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX IF NOT EXISTS jobs_title ON jobs(title_id);
            CREATE UNIQUE INDEX IF NOT EXISTS jobs_release_live ON jobs(release_id) WHERE state <> 'cancelled';
            CREATE TABLE IF NOT EXISTS submissions(key TEXT PRIMARY KEY, payload TEXT NOT NULL, job_ids TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS failures(job_id TEXT PRIMARY KEY REFERENCES jobs(id), count INTEGER NOT NULL, next_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS api_submissions(job_id TEXT PRIMARY KEY REFERENCES jobs(id), created_at INTEGER NOT NULL DEFAULT (unixepoch()));
            CREATE INDEX IF NOT EXISTS api_submissions_created_at ON api_submissions(created_at);
            CREATE TABLE IF NOT EXISTS outbox(
              id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES jobs(id), state TEXT NOT NULL,
              attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL DEFAULT (unixepoch()),
              sent_at INTEGER, given_up INTEGER NOT NULL DEFAULT 0, last_error TEXT,
              created_at INTEGER NOT NULL DEFAULT (unixepoch()));
            PRAGMA user_version=1;",
        )?;
        Ok(Self(conn))
    }

    pub fn cache(&self, releases: &[Release]) -> Result<()> {
        for r in releases {
            self.0.execute(
                "INSERT INTO releases(id,payload) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, cached_at=unixepoch()",
                params![r.id, serde_json::to_string(r)?],
            )?;
        }
        Ok(())
    }
    pub fn release(&self, id: &str) -> Result<Release> {
        let s: Option<String> = self.0.query_row("SELECT payload FROM releases WHERE id=?1", [id], |r| r.get(0)).optional()?;
        serde_json::from_str(&s.ok_or_else(|| Error::not_found("Release not cached; run releases or request first"))?)
            .map_err(Into::into)
    }

    fn query(&self, where_sql: &str, p: impl rusqlite::Params) -> Result<Vec<Job>> {
        let mut s = self.0.prepare(&format!("SELECT {COLUMNS} FROM jobs {where_sql} ORDER BY created_at, id"))?;
        let rows = s.query_map(p, row)?;
        let mut out = Vec::new();
        for r in rows {
            let (mut j, error, kind, seasons, plan) = r?;
            j.kind = if kind == "tv" { Kind::Tv } else { Kind::Movie };
            j.seasons = serde_json::from_str(&seasons)?;
            j.plan = serde_json::from_str(&plan)?;
            j.error = error.map(|e| serde_json::from_str(&e)).transpose()?;
            out.push(j);
        }
        Ok(out)
    }
    pub fn job(&self, id: &str) -> Result<Job> {
        self.query("WHERE id=?1", [id])?.pop().ok_or_else(|| Error::not_found("Unknown job ID"))
    }
    pub fn jobs(&self) -> Result<Vec<Job>> {
        self.query("", [])
    }
    pub fn active(&self) -> Result<Vec<Job>> {
        self.query(&format!("WHERE state IN ({})", in_list(ACTIVE)), [])
    }
    /// Jobs for a title that still provide (or will provide) it.
    pub fn live_for_title(&self, title_id: &str) -> Result<Vec<Job>> {
        Ok(self.query("WHERE title_id=?1", [title_id])?.into_iter().filter(|j| LIVE.contains(&j.state.as_str())).collect())
    }

    pub fn submission(&self, key: &str, payload: &str) -> Result<Option<Vec<Job>>> {
        let prev: Option<(String, String)> = self
            .0
            .query_row("SELECT payload,job_ids FROM submissions WHERE key=?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match prev {
            None => Ok(None),
            Some((p, _)) if p != payload => Err(Error::conflict("Idempotency key already used for a different submission")),
            Some((_, ids)) => {
                let ids: Vec<String> = serde_json::from_str(&ids)?;
                Ok(Some(ids.iter().map(|id| self.job(id)).collect::<Result<_>>()?))
            }
        }
    }
    /// Create jobs atomically with the idempotency record and API quota.
    /// Returns the jobs and whether anything new will be downloaded (a new
    /// job, or an existing season-pack job extended to more seasons).
    pub fn create(&mut self, key: &str, payload: &str, jobs: Vec<NewJob>, daily_limit: Option<u32>, max_active: u32) -> Result<(Vec<Job>, bool)> {
        if key.is_empty() || key.len() > 128 {
            return Err(Error::invalid("Idempotency key must contain 1–128 characters"));
        }
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some((p, ids)) = tx
            .query_row("SELECT payload,job_ids FROM submissions WHERE key=?1", [key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .optional()?
        {
            if p != payload {
                return Err(Error::conflict("Idempotency key already used for a different submission"));
            }
            drop(tx);
            let ids: Vec<String> = serde_json::from_str(&ids)?;
            return Ok((ids.iter().map(|id| self.job(id)).collect::<Result<_>>()?, false));
        }
        let mut ids = Vec::new();
        let mut fresh = 0;
        let mut extended = false;
        for j in &jobs {
            let existing: Option<(String, String, String, String, String)> = tx
                .query_row(
                    "SELECT id,title_id,state,seasons,plan FROM jobs WHERE release_id=?1 AND state<>'cancelled'",
                    [&j.release.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            if let Some((id, title_id, state, seasons, plan)) = existing {
                if title_id != j.title_id {
                    return Err(Error::conflict("This release already belongs to a job for another title"));
                }
                if state == "rejected" {
                    return Err(Error::new("release_rejected", "This release was already downloaded and failed verification; choose another one", 5));
                }
                let mut have: Vec<u16> = serde_json::from_str(&seasons)?;
                let add: Vec<u16> = j.seasons.iter().copied().filter(|s| !have.contains(s)).collect();
                if !add.is_empty() {
                    // Same season pack, more seasons: widen the job and send it
                    // back through file selection; finished files are kept.
                    let next = match state.as_str() {
                        "queued" | "adding" | "failed" => state.as_str(),
                        "downloading" | "stalled" | "ready" | "needs_attention" => "adding",
                        _ => {
                            return Err(Error::new("job_busy", "The job using this season pack is verifying or importing; retry in a few minutes", 5).retryable());
                        }
                    };
                    have.extend(add);
                    have.sort_unstable();
                    let mut plan: Value = serde_json::from_str(&plan)?;
                    let mut expected = plan["expected"].as_array().cloned().unwrap_or_default();
                    for e in j.plan["expected"].as_array().into_iter().flatten() {
                        if !expected.iter().any(|x| x["season"] == e["season"]) {
                            expected.push(e.clone());
                        }
                    }
                    plan["expected"] = json!(expected);
                    tx.execute(
                        "UPDATE jobs SET seasons=?2, plan=?3, state=?4, error=NULL, updated_at=unixepoch() WHERE id=?1 AND state=?5",
                        params![id, serde_json::to_string(&have)?, serde_json::to_string(&plan)?, next, state],
                    )?;
                    extended = true;
                }
                ids.push(id);
                continue;
            }
            fresh += 1;
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO jobs(id,title_id,kind,title,year,seasons,language,release_id,release_name,size_bytes,state,plan)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'queued',?11)",
                params![
                    id,
                    j.title_id,
                    if j.kind == Kind::Tv { "tv" } else { "movie" },
                    j.title,
                    j.year,
                    serde_json::to_string(&j.seasons)?,
                    j.language,
                    j.release.id,
                    j.release.name,
                    j.release.size_bytes as i64,
                    serde_json::to_string(&j.plan)?
                ],
            )?;
            if daily_limit.is_some() {
                tx.execute("INSERT INTO api_submissions(job_id) VALUES(?1)", [&id])?;
            }
            ids.push(id);
        }
        if fresh > 0 {
            let active: u32 = tx.query_row(
                &format!("SELECT count(*) FROM jobs WHERE state IN ({},'stalled')", in_list(ACTIVE)),
                [],
                |r| r.get(0),
            )?;
            if active > max_active {
                return Err(Error::conflict(format!(
                    "{max_active} jobs are already in progress; wait for some to finish before requesting more"
                )));
            }
            if let Some(limit) = daily_limit {
                let n: u32 = tx.query_row("SELECT count(*) FROM api_submissions WHERE created_at > unixepoch()-86400", [], |r| r.get(0))?;
                if n > limit {
                    return Err(Error::new(
                        "daily_quota_exceeded",
                        "The API limit for new downloads in the last 24 hours is reached; existing jobs can still be checked",
                        5,
                    ));
                }
            }
        }
        tx.execute("INSERT INTO submissions VALUES(?1,?2,?3)", params![key, payload, serde_json::to_string(&ids)?])?;
        tx.commit()?;
        Ok((ids.iter().map(|id| self.job(id)).collect::<Result<_>>()?, fresh > 0 || extended))
    }
    pub fn rejected_releases(&self) -> Result<Vec<String>> {
        let mut s = self.0.prepare("SELECT release_id FROM jobs WHERE state='rejected'")?;
        let rows = s.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
    /// Serialize cancellation against set_hash, before any client-side effects.
    pub fn cancel_before_add(&self, id: &str) -> Result<()> {
        let n = self.0.execute(
            "UPDATE jobs SET state='cancelled', error=NULL, updated_at=unixepoch()
             WHERE id=?1 AND torrent_hash IS NULL AND state IN ('queued','failed','rejected')", [id])?;
        if n == 0 {
            return Err(Error::conflict("Cancellation is only available before submission to qBittorrent. Keep private torrents seeding"));
        }
        Ok(())
    }

    /// Conditional state change; queues a notification in the same
    /// transaction when the new state is actionable. Returns false when the
    /// job had already moved on (e.g. cancelled concurrently).
    pub fn transition(&mut self, id: &str, from: &str, to: &str, error: Option<&Error>, plan: Option<&Value>) -> Result<bool> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let e = error.map(serde_json::to_string).transpose()?;
        let changed = match plan {
            Some(p) => tx.execute(
                "UPDATE jobs SET state=?3,error=?4,plan=?5,updated_at=unixepoch() WHERE id=?1 AND state=?2",
                params![id, from, to, e, serde_json::to_string(p)?],
            )?,
            None => tx.execute("UPDATE jobs SET state=?3,error=?4,updated_at=unixepoch() WHERE id=?1 AND state=?2", params![id, from, to, e])?,
        };
        if changed == 1 && from != to && NOTIFY.contains(&to) {
            tx.execute("INSERT INTO outbox(job_id,state) VALUES(?1,?2)", params![id, to])?;
        }
        if changed == 1 && from != to {
            tx.execute("DELETE FROM failures WHERE job_id=?1", [id])?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }
    pub fn set_plan(&self, id: &str, plan: &Value) -> Result<()> {
        self.0.execute("UPDATE jobs SET plan=?2,updated_at=unixepoch() WHERE id=?1", params![id, serde_json::to_string(plan)?])?;
        Ok(())
    }
    pub fn set_hash(&self, id: &str, hash: &str) -> Result<()> {
        let other: Option<String> = self
            .0
            .query_row("SELECT id FROM jobs WHERE torrent_hash=?1 AND id!=?2", params![hash, id], |r| r.get(0))
            .optional()?;
        if other.is_some() {
            return Err(Error::conflict("This torrent already belongs to another job"));
        }
        if self.0.execute("UPDATE jobs SET torrent_hash=?2 WHERE id=?1 AND state='queued'", params![id, hash])? != 1 {
            return Err(Error::conflict("Job changed before torrent submission"));
        }
        Ok(())
    }
    pub fn progress(&self, id: &str, progress: f64, eta: Option<i64>, client_state: &str, done: u64, moved: bool) -> Result<()> {
        self.0.execute(
            "UPDATE jobs SET progress=?2, eta_seconds=?3, client_state=?4, done_bytes=?5,
             last_progress_at=CASE WHEN ?6 THEN unixepoch() ELSE last_progress_at END WHERE id=?1",
            params![id, progress, eta, client_state, done as i64, moved],
        )?;
        Ok(())
    }
    pub fn touch_progress(&self, id: &str) -> Result<()> {
        self.0.execute("UPDATE jobs SET last_progress_at=unixepoch() WHERE id=?1", [id])?;
        Ok(())
    }

    /// Exponential backoff with jitter for transient failures: 15 s doubling
    /// to 30 min. Returns the consecutive failure count.
    pub fn failure(&self, id: &str) -> Result<u32> {
        let count: u32 = self
            .0
            .query_row("SELECT count FROM failures WHERE job_id=?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or(0)
            + 1;
        let delay = (15u64 << count.min(7)).min(1800);
        let delay = delay / 2 + fastrand::u64(0..=delay / 2);
        self.0.execute(
            "INSERT INTO failures VALUES(?1,?2,unixepoch()+?3) ON CONFLICT(job_id) DO UPDATE SET count=?2, next_at=unixepoch()+?3",
            params![id, count, delay as i64],
        )?;
        Ok(count)
    }
    pub fn clear_failure(&self, id: &str) -> Result<()> {
        self.0.execute("DELETE FROM failures WHERE job_id=?1", [id])?;
        Ok(())
    }
    pub fn due(&self, id: &str) -> Result<bool> {
        let next: Option<i64> = self.0.query_row("SELECT next_at FROM failures WHERE job_id=?1", [id], |r| r.get(0)).optional()?;
        let now: i64 = self.0.query_row("SELECT unixepoch()", [], |r| r.get(0))?;
        Ok(next.is_none_or(|n| n <= now))
    }

    pub fn pending_notifications(&self) -> Result<Vec<(i64, String, String, u32)>> {
        let mut s = self.0.prepare(
            "SELECT id,job_id,state,attempts FROM outbox WHERE sent_at IS NULL AND given_up=0 AND next_at<=unixepoch() ORDER BY id LIMIT 5",
        )?;
        let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
    pub fn notification_sent(&self, id: i64) -> Result<()> {
        self.0.execute("UPDATE outbox SET sent_at=unixepoch(), attempts=attempts+1 WHERE id=?1", [id])?;
        Ok(())
    }
    /// Up to 6 attempts over roughly an hour; then give up visibly.
    pub fn notification_failed(&self, id: i64, attempts: u32, error: &str) -> Result<bool> {
        let give_up = attempts + 1 >= 6;
        let delay = 60u64 << attempts.min(5);
        self.0.execute(
            "UPDATE outbox SET attempts=attempts+1, last_error=?2, given_up=?3, next_at=unixepoch()+?4 WHERE id=?1",
            params![id, error, give_up, (delay + fastrand::u64(0..=30)) as i64],
        )?;
        Ok(give_up)
    }
    pub fn notification_status(&self, job_id: &str) -> Result<Value> {
        let r: Option<(String, Option<i64>, u32, bool)> = self
            .0
            .query_row(
                "SELECT state,sent_at,attempts,given_up FROM outbox WHERE job_id=?1 ORDER BY id DESC LIMIT 1",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(match r {
            None => Value::Null,
            Some((state, sent, attempts, given_up)) => json!({
                "state": state,
                "status": if sent.is_some() { "sent" } else if given_up { "failed" } else { "pending" },
                "attempts": attempts,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(id: &str) -> Release {
        Release {
            id: id.into(),
            tracker: "shareisland".into(),
            name: "Film (2000) 2160p ITA".into(),
            size_bytes: 10,
            seeders: 1,
            leechers: 0,
            tmdb_id: None,
            freeleech_percent: 0,
            audio_it: false,
            audio_en: false,
            category: None,
            implied_resolution: None,
        }
    }
    fn new_job<'a>(r: &'a Release, title: &'a str) -> NewJob<'a> {
        NewJob { title_id: title, kind: Kind::Movie, title: "Film", year: Some(2000), seasons: vec![], language: "it", release: r, plan: json!({}) }
    }
    #[test]
    fn cancellation_and_client_submission_are_mutually_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let mut db = Db::open(&crate::config::test_config(d.path())).unwrap();
        for (id, cancel_first) in [("1", true), ("2", false)] {
            let r = release(&format!("shareisland:{id}"));
            let (jobs, _) = db.create(id, id, vec![new_job(&r, id)], None, 10).unwrap();
            let job = &jobs[0].id;
            if cancel_first {
                db.cancel_before_add(job).unwrap();
                assert!(db.set_hash(job, "hash").is_err());
            } else {
                db.set_hash(job, "hash").unwrap();
                assert!(db.cancel_before_add(job).is_err());
            }
        }
    }
    #[test]
    fn idempotent_creation_quota_and_conditional_transitions() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::config::test_config(d.path());
        let mut db = Db::open(&c).unwrap();
        let r = release("shareisland:a");
        let (a, fresh) = db.create("k1", "p1", vec![new_job(&r, "tmdb:movie:1")], Some(2), 10).unwrap();
        assert!(fresh);
        let (again, fresh) = db.create("k1", "p1", vec![new_job(&r, "tmdb:movie:1")], Some(2), 10).unwrap();
        assert_eq!(a[0].id, again[0].id);
        assert!(!fresh);
        assert_eq!(db.create("k1", "other", vec![], None, 10).unwrap_err().code, "conflict");
        // Same release under a new key reuses the job and costs no quota.
        let (reuse, fresh) = db.create("k2", "p2", vec![new_job(&r, "tmdb:movie:1")], Some(1), 10).unwrap();
        assert_eq!(reuse[0].id, a[0].id);
        assert!(!fresh);
        let r2 = release("shareisland:b");
        let r3 = release("shareisland:c");
        db.create("k3", "p3", vec![new_job(&r2, "tmdb:movie:2")], Some(2), 10).unwrap();
        assert_eq!(db.create("k4", "p4", vec![new_job(&r3, "tmdb:movie:3")], Some(2), 10).unwrap_err().code, "daily_quota_exceeded");
        assert!(db.submission("k4", "p4").unwrap().is_none(), "failed creation must not consume the key");
        let id = &a[0].id;
        assert!(db.transition(id, "queued", "adding", None, None).unwrap());
        assert!(!db.transition(id, "queued", "adding", None, None).unwrap());
        assert!(db.transition(id, "adding", "failed", Some(&Error::dependency("x")), None).unwrap());
        assert_eq!(db.pending_notifications().unwrap().len(), 1);
        assert_eq!(db.live_for_title("tmdb:movie:1").unwrap().len(), 0);
        // A cancelled release can be requested again as a new job.
        let r4 = release("shareisland:d");
        let (x, _) = db.create("k5", "p5", vec![new_job(&r4, "tmdb:movie:4")], None, 10).unwrap();
        assert!(db.transition(&x[0].id, "queued", "cancelled", None, None).unwrap());
        let (y, fresh) = db.create("k6", "p6", vec![new_job(&r4, "tmdb:movie:4")], None, 10).unwrap();
        assert!(fresh && y[0].id != x[0].id);
    }
    #[test]
    fn season_pack_jobs_extend_to_new_seasons() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::config::test_config(d.path());
        let mut db = Db::open(&c).unwrap();
        let r = release("shareisland:pack");
        let tv = |seasons: Vec<u16>| NewJob {
            title_id: "tmdb:tv:1", kind: Kind::Tv, title: "Show", year: Some(2008), seasons: seasons.clone(), language: "it", release: &r,
            plan: json!({"expected": seasons.iter().map(|s| json!({"season": s, "episodes": 8})).collect::<Vec<_>>()}),
        };
        let (a, _) = db.create("t1", "p1", vec![tv(vec![1])], None, 10).unwrap();
        db.transition(&a[0].id, "queued", "adding", None, None).unwrap();
        db.transition(&a[0].id, "adding", "downloading", None, None).unwrap();
        db.transition(&a[0].id, "downloading", "verifying", None, None).unwrap();
        db.transition(&a[0].id, "verifying", "importing", None, None).unwrap();
        db.transition(&a[0].id, "importing", "publishing", None, None).unwrap();
        db.transition(&a[0].id, "publishing", "ready", None, None).unwrap();
        let (b, changed) = db.create("t2", "p2", vec![tv(vec![2])], None, 10).unwrap();
        assert!(changed);
        assert_eq!(b[0].id, a[0].id);
        assert_eq!((b[0].state.as_str(), b[0].seasons.clone()), ("adding", vec![1, 2]));
        assert_eq!(b[0].plan["expected"].as_array().unwrap().len(), 2);
    }
}
