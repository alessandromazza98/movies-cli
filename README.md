# Movies CLI

Rust CLI, SQLite worker and authenticated HTTP API that runs this chain:

1. Find a movie or TV series on TMDB (Italian metadata).
2. Choose the best release on Il Corsaro Blu: Italian audio, at least 1080p,
   2160p preferred.
3. Download it with qBittorrent.
4. Verify the files with ffprobe.
5. Hardlink them into a Jellyfin library.
6. Confirm Jellyfin indexed them, then email Instinct.

Output is one JSON envelope on stdout (`{"ok":true,"data":…}` or
`{"ok":false,"error":{code,message,retryable}}`). Worker events go to
stderr/journald. It is built for agents first; `--human` pretty-prints the
same JSON.

## Commands

```sh
movies search "Il gladiatore" [--kind movie|tv] [--year 2000]
movies releases tmdb:movie:98 [--seasons 1,2] [--language it|en]
movies request "Il gladiatore" [--kind movie] [--idempotency-key K]
movies request --title-id tmdb:tv:1396 --seasons 1,2
movies select icb:<hash> --title-id tmdb:movie:98
movies jobs | status JOB | retry JOB | cancel JOB
movies check [--create-category]
movies worker [--once]
movies serve
```

`request` returns `data.status`:

| Status | Meaning |
|---|---|
| `queued` | Jobs were created. |
| `existing` | The title or its seasons are already downloading or downloaded. Nothing new was created. |
| `clarification_required` | Either the title is ambiguous (pick a `title_id`) or no release is a confident automatic match (pick a `release_id` and use `select`). |
| `no_eligible_release` | Nothing passed the filters. The `reasons` say why. |
| `not_found` | TMDB has no matching title. |

Statuses that need an answer exit with code 3.

Other exit codes:

| Code | Meaning |
|---|---|
| 2 | Invalid input or config |
| 4 | Dependency failure |
| 5 | Conflict or restriction |
| 6 | Content rejected |
| 7 | Local storage or internal failure |

## Il Corsaro Blu

The adapter logs in with the form login and keeps the session cookie in
`state/icb-session`. An expired or rejected session is an error
(`tracker_auth_failed` / `tracker_auth_expired`), never an empty result.
After a failed login it waits 10 minutes before trying again, to avoid
lockouts.

- **What it searches:** HD-capable categories only (UHD, 1080p, BDRip,
  generic film/TV, anime, cartoons, documentaries).
- **Paging:** most-seeded first, up to 4 result pages; `truncated` reports
  anything beyond that.
- **Query normalization:** queries are normalized because the site's search
  finds nothing for "l'ultimo samurai" but matches "l ultimo samurai".
- **Pacing:** at most one request every 2 s.

Most listings are **magnet links to public torrents**, not `.torrent` files
from the site. Their tracker lists are mangled, so each magnet is rebuilt
from its info hash, the name, and the well-formed announce URLs found in the
list. Magnet jobs:

1. are added to qBittorrent with `stopCondition=MetadataReceived`;
2. wait up to 6 h for metadata (otherwise `stalled` with
   `metadata_unavailable`);
3. export the `.torrent` from qBittorrent and check its info hash;
4. then follow the same file selection as `.torrent` releases.

Rows that do have a `download.php?id=<info hash>` link are fetched from the
site with the session cookie and checked against that hash. Public swarms
show the home IP address to every peer.

## Selection policy

Release names are untrusted. They only feed the parser (`src/release.rs`) and
are never used for paths, URLs or notification text.

A release is **rejected** if any of these is true:

- The title does not match TMDB, or the year is wrong.
- A TV release for a movie request, or the wrong or unknown season.
- It is a single episode.
- Below `policy.min_resolution` (1080), or the resolution is unknown.
- Cam, telesync, screener, or mic/line-dubbed audio (`MD`/`LD`).
- A disc image (BDMV/ISO/BD50…) or 3D.
- No sign of the requested audio language (`SUB ITA` alone means English
  audio). When the name is the only obstacle, the listing's description
  (uploader template `Audio 1: ITA …` or MediaInfo `Audio #1 … Lingua:
  Italiano`) is read for the best `policy.description_checks` (default 3, 0
  disables) such releases. Subtitle sections never count. A failed read keeps
  the release rejected with reason `description_unavailable`.
- No seeders.
- Above the size limits.
- Suspiciously small.
- A 2160p Dolby Vision remux (probably profile 7). Set
  `policy.allow_dv_profile7` once the Streamer is confirmed to play these.

Eligible releases are ranked by, in order:

1. Resolution
2. Full season over partial (TV)
3. Healthy: 3 or more seeders
4. Source: Remux > BluRay > WEB-DL > WEBRip > HDTV
5. HDR
6. Explicit `ITA` over `MULTI`
7. Requested-season coverage
8. Size (the best available hint of bitrate)
9. Seeders

Language evidence is read only after the title, with subtitle lists ("Subs
ENG ITA", "SUBITA", "Multi-Sub") removed first. A release marked only `MULTI`
is never chosen automatically. Releases that already failed verification are
excluded.

A release is chosen automatically only on an exact title match. Movies also
need a matching year. Anything else is returned for an explicit `select`.

`select --force` (API: `"force": true`) downloads a release the owner has
verified, skipping every listing filter. The job's plan records `forced` and
the overridden reasons. The worker then reports resolution, language, Dolby
Vision profile 7 and size findings as warnings instead of rejecting. Info-hash
checks, path safety, "no audio at all" and the free-space reserve still apply.

TMDB titles are resolved automatically only when unambiguous: a single exact
name match, or an exact match at least 3× more popular than the next one.

## Worker states

`queued` → `adding` → `downloading` → `verifying` → `importing` →
`publishing` → `ready`

- **adding:** the torrent is added stopped. Samples, archives, executables,
  extras and unrequested seasons are deselected before anything downloads.
- **verifying:** ffprobe checks the resolution, the requested audio language
  and the Dolby Vision profile.
- **importing:** files are hardlinked into
  `Title (Year) [tmdbid-N]/Title (Year) [tmdbid-N] - 2160p WEB-DL.mkv` or
  `Show (Year) [tmdbid-N]/Season 01/Show (Year) S01E01.mkv`.
- **publishing:** waits until Jellyfin lists the item.

Other states:

| State | Meaning |
|---|---|
| `stalled` | No progress for `policy.stall_hours`. |
| `rejected` | Content failed a check. |
| `needs_attention` | Unmapped episodes, a library conflict, or not indexed after 30 minutes. |
| `failed` | Unrecoverable, or transient failures kept recurring. |
| `cancelled` | Stopped on request. |

- **Retries:** transient failures back off exponentially with jitter (15 s up
  to 30 min). A job fails after 8 consecutive transient failures.
- **Retry command:** `retry` resumes `failed` (from queued, reconciling by info
  hash), `stalled` (keeps downloading) and `needs_attention` (re-verifies).
- **Cancel command:** `cancel` deletes the download only when nothing has been
  placed in the library yet.

Each step is idempotent: the info hash is persisted before the add, and
hardlinks are no-ops when they already exist.

Missing episodes are reported in `result.missing_episodes`. Partial seasons are
never silent.

## Notifications

When a job reaches `ready`, `stalled`, `rejected`, `needs_attention` or
`failed`, the same SQLite transaction writes an outbox row. The worker emails
`notify.to` (Instinct's inbox):

- **Content:** job ID, state, TMDB title, title ID, seasons and error code.
  Nothing from the tracker.
- **Retries:** up to 6 attempts over about an hour. `status` then shows
  `result.notification.status = failed`.
- **Trust:** the email is only a wake-up signal. Instinct must confirm with
  `status`.

## API

The API listens on `127.0.0.1:8792`, behind Apache at
`https://movies.example.com` (`deploy/apache-movies.conf`).

Public routes:

- `POST /v1/operations`
- `GET /v1/help` (authenticated)
- `GET /openapi.json`

Authentication:

- Bearer `api_token` is the owner credential.
- `api.client_token` is Instinct's.

Limits:

- Authentication runs before parsing.
- Requests are limited to 8 KiB, 2 concurrent operations, a 120 s deadline and
  `api.requests_per_minute` per credential role.
- The client may create `api.jobs_per_day` new jobs per rolling 24 h; the owner
  and the CLI have no daily quota.
- At most `policy.max_active_jobs` jobs can be active.

Health endpoints are local only:

- `/health/live` checks only that the process runs.
- `/health/ready` returns 503 when SQLite, qBittorrent, Jellyfin, free space
  above `policy.min_free_bytes`, or same-filesystem hardlinking is broken.

## Storage and seeding

Downloads go to `/data/downloads/movies-cli/<job-id>/` (inside qBittorrent:
`/downloads/movies-cli/<job-id>/`). The library is `/data/media/{movies,tv}`,
mounted read-only into Jellyfin as `/media`.

- **Hardlinks:** both trees must be on one filesystem, and the worker unit
  writes through a single `/data` mount for the same reason.
- **Seeding:** torrents inherit qBittorrent's global 14-day limit.
- **Freeing space:** delete **both** the torrent (with files) in qBittorrent
  and the library folder.
- **Space check:** before adding, the worker requires the new download, plus
  other pending downloads, plus the reserve to fit in free space.

## Build

```sh
cargo test --locked -j 3
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked -j 3
install -m 0755 target/release/movies bin/movies
movies check --create-category
```

Requires `ffprobe` (`apt install ffmpeg`). The config holds secrets and must
be mode 0600. See `runtime/LOCAL_DEPLOYMENT.md` for this server's
installation.
