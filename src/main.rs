mod api;
mod config;
mod core;
mod db;
mod error;
mod http;
mod shareisland;
mod jellyfin;
mod media;
mod notify;
mod qbit;
mod release;
mod select;
mod tmdb;
mod torrent;
mod trackers;
mod worker;

use clap::{Parser, Subcommand};
use error::{Error, Result};
use serde_json::{Value, json};
use std::{os::unix::fs::MetadataExt, path::PathBuf};

#[derive(Parser)]
#[command(name = "movies", version, about = "Agent-first movie and TV search, download and Jellyfin import")]
struct Cli {
    #[arg(long, global = true, env = "MOVIES_CONFIG", default_value = "config.json")]
    config: PathBuf,
    #[arg(long, global = true)]
    human: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Test TMDB, Share Island, qBittorrent, Jellyfin, SMTP, ffprobe and storage. Sends no email.
    Check {
        #[arg(long)]
        create_category: bool,
    },
    /// Identify titles on TMDB (read-only).
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        year: Option<u16>,
    },
    /// Ranked tracker releases for a title ID (read-only).
    Releases {
        title_id: String,
        #[arg(long, value_delimiter = ',')]
        seasons: Option<Vec<u16>>,
        #[arg(long)]
        language: Option<String>,
    },
    /// Pick the best release and start downloading.
    Request {
        query: Option<String>,
        #[arg(long)]
        title_id: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        year: Option<u16>,
        #[arg(long, value_delimiter = ',')]
        seasons: Option<Vec<u16>>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Download one specific release.
    Select {
        release_id: String,
        #[arg(long)]
        title_id: String,
        #[arg(long, value_delimiter = ',')]
        seasons: Option<Vec<u16>>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Skip the listing filters (resolution, language, size, title…);
        /// the worker reports those findings as warnings instead.
        #[arg(long)]
        force: bool,
    },
    Jobs,
    Status {
        job_id: String,
    },
    Retry {
        job_id: String,
    },
    Cancel {
        job_id: String,
    },
    /// Foreground daemon; run under the systemd unit.
    Worker {
        #[arg(long)]
        once: bool,
    },
    Serve {
        #[arg(long, default_value = "127.0.0.1:8792")]
        listen: std::net::SocketAddr,
    },
}

/// Local dependencies whose failure makes the service unable to deliver.
pub fn readiness(c: &config::Config) -> (bool, Value) {
    let mut checks = Vec::new();
    let mut ok = true;
    let mut record = |name: &str, r: Result<Value>| match r {
        Ok(v) => checks.push(json!({"dependency":name,"ok":true,"detail":v})),
        Err(e) => {
            ok = false;
            checks.push(json!({"dependency":name,"ok":false,"error":e}));
        }
    };
    record("database", db::Db::open(c).map(|_| Value::Null));
    record(
        "worker",
        std::fs::read_to_string(c.state_dir.join("worker-heartbeat"))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|t| worker::now() - t)
            .filter(|age| *age < 180)
            .map(|age| json!({"heartbeat_age_seconds": age}))
            .ok_or_else(|| Error::new("worker_not_running", "No worker heartbeat in the last 3 minutes; check movies-worker.service", 7)),
    );
    record("qbittorrent", qbit::Qb::connect(c).and_then(|q| q.category(false)).map(|_| Value::Null));
    record("jellyfin", jellyfin::health(c).map(|_| Value::Null));
    record(
        "storage",
        (|| {
            let free = fs2::available_space(&c.qbittorrent.local_dir)?;
            if free < c.policy.min_free_bytes {
                return Err(Error::new("insufficient_space", format!("Only {} GiB free; reserve is {} GiB", free >> 30, c.policy.min_free_bytes >> 30), 7));
            }
            let dev = std::fs::metadata(&c.qbittorrent.local_dir)?.dev();
            for d in [&c.library.movies_dir, &c.library.tv_dir] {
                let m = std::fs::metadata(d)?;
                if m.dev() != dev {
                    return Err(Error::internal("Library and downloads are on different filesystems; hardlinks would fail"));
                }
                if m.permissions().readonly() {
                    return Err(Error::internal("Library directory is read-only"));
                }
            }
            Ok(json!({"free_gib": free >> 30}))
        })(),
    );
    (ok, json!({"ready":ok,"checks":checks}))
}

fn check(c: &config::Config, create_category: bool) -> Result<Value> {
    let category = create_category.then(|| qbit::Qb::connect(c).and_then(|q| q.category(true)));
    let (ready, base) = readiness(c);
    let mut checks: Vec<Value> = base["checks"].as_array().cloned().unwrap_or_default();
    let mut failed = !ready;
    let mut record = |name: &str, r: Result<Value>| match r {
        Ok(v) => checks.push(json!({"dependency":name,"ok":true,"detail":v})),
        Err(e) => {
            failed = true;
            checks.push(json!({"dependency":name,"ok":false,"error":e}));
        }
    };
    if let Some(r) = category {
        record("qbittorrent_category_created", r.map(|_| json!("ok")));
    }
    record("tmdb", tmdb::search(c, "Il gladiatore", Some(tmdb::Kind::Movie), Some(2000)).map(|t| json!({"results": t.len()})));
    record("shareisland", tmdb::details(c, "tmdb:movie:98")
        .and_then(|t| shareisland::search(c, &t))
        .map(|p| json!({"results": p.releases.len(), "searches": p.report})));
    record(
        "ffprobe",
        std::process::Command::new("ffprobe")
            .arg("-version")
            .output()
            .map_err(|_| Error::internal("ffprobe is not installed"))
            .and_then(|o| if o.status.success() { Ok(json!("ok")) } else { Err(Error::internal("ffprobe failed")) }),
    );
    record(
        "smtp",
        match &c.notify {
            None => Ok(json!("notifications disabled")),
            Some(n) => notify::transport(n).and_then(|t| match t.test_connection() {
                Ok(true) => Ok(json!("ok")),
                _ => Err(Error::dependency("SMTP connection/authentication test")),
            }),
        },
    );
    if failed {
        return Err(Error::new("connection_check_failed", serde_json::to_string(&checks)?, 4));
    }
    Ok(json!({"checks": checks}))
}

fn key(k: &Option<String>) -> String {
    k.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}
fn run(cli: &Cli) -> Result<Value> {
    let c = config::Config::load(&cli.config)?;
    let action = match &cli.command {
        Command::Check { create_category } => return check(&c, *create_category),
        Command::Worker { once } => {
            let _lock = worker::lock(&c)?;
            let mut db = db::Db::open(&c)?;
            let mut wait = 15;
            loop {
                match worker::tick(&c, &mut db) {
                    Ok(events) if *once => return Ok(events),
                    Ok(events) => {
                        for e in events["events"].as_array().into_iter().flatten() {
                            eprintln!("{e}");
                        }
                        std::fs::write(c.state_dir.join("worker-heartbeat"), worker::now().to_string())?;
                        wait = 15;
                    }
                    Err(e) if *once => return Err(e),
                    // Never exit on a failed tick: log, back off, try again.
                    // Readiness reports the stale heartbeat meanwhile.
                    Err(e) => {
                        wait = (wait * 2).min(300);
                        eprintln!("{}", json!({"event":"worker_tick_failed","error":e,"retry_in_seconds":wait}));
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(wait));
            }
        }
        Command::Serve { listen } => {
            api::serve(c, *listen)?;
            return Ok(json!({"stopped": true}));
        }
        Command::Search { query, kind, year } => core::Action::Search { query: query.clone(), kind: kind.clone(), year: *year },
        Command::Releases { title_id, seasons, language } => {
            core::Action::Releases { title_id: title_id.clone(), seasons: seasons.clone(), language: language.clone() }
        }
        Command::Request { query, title_id, kind, year, seasons, language, idempotency_key } => core::Action::Request {
            query: query.clone(),
            title_id: title_id.clone(),
            kind: kind.clone(),
            year: *year,
            seasons: seasons.clone(),
            language: language.clone(),
            idempotency_key: key(idempotency_key),
        },
        Command::Select { release_id, title_id, seasons, language, idempotency_key, force } => core::Action::Select {
            release_id: release_id.clone(),
            title_id: title_id.clone(),
            seasons: seasons.clone(),
            language: language.clone(),
            idempotency_key: key(idempotency_key),
            force: *force,
        },
        Command::Jobs => core::Action::Jobs {},
        Command::Status { job_id } => core::Action::Status { job_id: job_id.clone() },
        Command::Retry { job_id } => core::Action::Retry { job_id: job_id.clone() },
        Command::Cancel { job_id } => core::Action::Cancel { job_id: job_id.clone() },
    };
    core::execute(&c, action, None)
}
fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion) {
                print!("{e}");
                return;
            }
            println!("{}", json!({"ok":false,"error":Error::invalid("Invalid command arguments; run movies --help")}));
            std::process::exit(2);
        }
    };
    match run(&cli) {
        Ok(data) => {
            let needs_answer = matches!(data["status"].as_str(), Some("clarification_required" | "no_eligible_release" | "not_found"));
            let v = json!({"ok":true,"data":data});
            if cli.human {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                println!("{v}");
            }
            if needs_answer {
                std::process::exit(3);
            }
        }
        Err(e) => {
            let exit = e.exit;
            println!("{}", json!({"ok":false,"error":e}));
            std::process::exit(exit);
        }
    }
}
