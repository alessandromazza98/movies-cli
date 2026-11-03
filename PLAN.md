# movies-cli plan

Status: v1 built and deployed on 2026-10-31 (movies + TV, API, notifications). See README.md and runtime/LOCAL_DEPLOYMENT.md.

## Goal

Ask Instinct on WhatsApp for a movie or TV series. The server finds the best
release with Italian audio (2160p preferred, never below 1080p), downloads it
with the existing qBittorrent, files it into a Jellyfin library, and tells
Instinct when it is ready to watch. Playback is on the LG TV through the
Google TV Streamer 4K on the same LAN.

## Decisions

| Topic | Decision |
|---|---|
| Language | Rust. Reuse ebook-cli's patterns: JSON envelope, exit codes, idempotency keys, SQLite jobs, worker lock, bearer-token API behind Apache. Copy them; no shared crate yet. |
| Names | Repo `movies-cli`, binary `movies`, API `movies.example.com` → `127.0.0.1:8792`, units `movies-api` and `movies-worker`. |
| Identity | TMDB with `it-IT` locale. The TMDB ID also names the Jellyfin folders (`[tmdbid-N]`), so matching is exact. |
| Trackers | Direct adapters, no Prowlarr. Two adapter types cover every realistic Italian option (see below). |
| Playback | Jellyfin in Docker, LAN only. Jellyfin app on the Streamer, with Kodi + the Jellyfin add-on as fallback. Ubuntu's kernel has no RKMPP, so video cannot be transcoded: direct play only. Audio-only transcoding is acceptable. |
| Audio | TV speakers. Lossless audio adds nothing, so audio codec is ignored in ranking. The only requirement is an Italian track, unless English is requested. |
| Quality | Video only: 2160p > 1080p; Remux > BluRay encode > WEB-DL > WEBRip; HDR > SDR. Only formats confirmed playable in Phase 0 qualify (Dolby Vision profile 7 is excluded unless its HDR10 fallback works). Never below 1080p. |
| Selection | Automatic when the TMDB identity is unique and a release passes the filters. An ambiguous identity returns `clarification_required`; Instinct may resolve it itself by passing a TMDB ID. |
| Guardrails (in place of manual confirmation) | Per-job cap of 100 GiB per movie and 300 GiB per season. 100 GiB free-space reserve. Restricted token limited to 5 new jobs per rolling 24 h. Repeating a request for a title that is already active or ready returns the existing job. |
| Storage | NVMe `/data` (about 1.7 TB free). Downloads and library share one filesystem so imports are hardlinks. |
| Seeding | Inherit qBittorrent's global 14-day limit, action Stop torrent. Cleanup is manual for now. |
| Notifications | Email to Instinct's inbox when a job reaches an actionable state, plus a scheduled fallback check on Instinct's side. The email is only a wake-up signal; `status` is the source of truth. |

## Trackers (checked 2026-10-31)

| Tracker | Type | Engine and access | Signups |
|---|---|---|---|
| Il Corsaro Blu | semi-private, ratioless | XBTIT, HTML, form login, no ID search | already a member |
| Girotorrent | private, minimum ratio 0.5 | xbtitFM, HTML, form login, no ID search | **open** |
| ilDraGoNeRo | semi-private | phpBB forum; releases are forum posts | open (poor fit: free-form posts) |
| Share Island | private | UNIT3D JSON API, bearer token, tmdbId search | invite only |
| ItaTorrents | private, 7-day minimum seeding | UNIT3D JSON API, tmdbId search | invite only |
| HDTorrents.it | private, pay to download | UNIT3D JSON API | invite only |
| Araba Fenice | private | xbtitFM, HTML, IMDb search | invite only |
| FutureTorrent | private, pay to download | TS Special Edition, HTML | closed |
| TrackerZero | private, pay to download | custom JSON API | unknown (signup page needs JavaScript) |

Adapter types:

- `xbtit_html`: Il Corsaro Blu now, plus Girotorrent if joined. Selectors are
  configured per site and tested against saved real pages. An expired session is
  reported as `tracker_auth_expired`, never as an empty result.
- `unit3d_api`: Share Island, ItaTorrents and HDTorrents. All share the same
  API: `GET /api/torrents/filter` with `tmdbId`, `seasonNumber` and `Authorization: Bearer`.

Results from several trackers are merged and duplicates removed by normalized
name and size, then ranked together.

## Architecture

```
WhatsApp → Instinct ──HTTPS + bearer──▶ Apache (movies.example.com)
                                            │
                                 movies-api 127.0.0.1:8792 ── SQLite (jobs, outbox)
                                 movies-worker (systemd)
                                            │
      TMDB ── tracker adapters ── qBittorrent (category movies-cli) ── ffprobe ── Jellyfin API ── SMTP
                                            │
          /data/downloads/movies-cli ──hardlink──▶ /data/media/{movies,tv}
                                                              │
                                   Jellyfin (Docker, <server-lan-ip>:8096)
                                                              │
                                    Google TV Streamer → Jellyfin app
```

## Request flow

1. **Identify.** Look up the title on TMDB in Italian and get candidates with year
   and type. Ambiguous results return `clarification_required`.
2. **Search.** ICB by Italian and original title in its UHD (25), Movie 1080p (13)
   and TV 1080p (19) categories. UNIT3D trackers by `tmdbId`. Release IDs look
   like `icb:<id>`, `giro:<id>`, `si:<id>`.
3. **Parse and filter.** Read resolution, source, HDR or Dolby Vision, codec,
   audio languages (`ITA`, `iTA-ENG`, `MULTI`), season and episode (`S01E01`,
   `1x01`, `Stagione 1`, `Completa`) and year from the release name. Reject a
   release when any of these holds:
   - below 1080p
   - no Italian audio
   - cam, telesync or screener copy
   - full disc image (BDMV, ISO, BD50, BD66)
   - title or year mismatch with TMDB
   - too few seeders
   - over the per-job cap
4. **Rank** by the quality order above, then by seeders.
5. **Download.**
   - Check free space first: torrent size plus the reserve.
   - Fetch the `.torrent` from the tracker itself. If a link points to a
     third-party cache, its info hash must match the tracker's listing.
   - Add it in category `movies-cli`.
6. **Verify.** ffprobe must find an Italian audio track and the promised
   resolution.
   - Only video and subtitle files are imported. Executables, archives, samples
     and unsafe paths are dropped.
   - Untagged audio is flagged `language_unverified`. Audio tagged without
     Italian is rejected.
7. **Import.** Hardlink into `movies/Title (Year) [tmdbid-N]/…` or
   `tv/Show (Year) [tmdbid-N]/Season 01/Show S01E01.mkv`. Season-pack files
   that cannot be mapped to an episode put the job into `needs_attention` with a
   list of those files.
8. **Ready.** Trigger a Jellyfin library refresh and confirm through its API
   that the item is visible.
9. **Notify.** Email Instinct (see below).

States: `queued` → `downloading` → `verifying` → `importing` → `ready`.
Failure states:

- `stalled`: no progress for 12 h; reports the next candidate release.
- `rejected`: verification failed.
- `needs_attention`: some files could not be mapped.
- `failed`: unrecoverable error.

## Notifications

- **When:** a job reaches `ready`, `failed`, `stalled`, `rejected` or
  `needs_attention`.
- **Outbox:** each email is recorded in a SQLite outbox inside the same
  transaction as the state change, so a crash cannot lose it.
- **Retries:** up to 6 attempts with exponential backoff and jitter (about 1 h in
  total). After that the job records `notification_failed`, an error is logged,
  and Instinct's fallback check catches it.
- **Content:** subject `[movies-cli] <state> <job_id>`. Body holds only:
  - job ID and state
  - kind (movie or TV) and TMDB ID
  - TMDB title and year (printable characters only, length-limited)
  - error code

  It never contains tracker release names or file paths. Tracker text is
  untrusted and could carry prompt injection.
- **Duplicates:** a stable Message-ID per job and state. A duplicate email is
  harmless because Instinct confirms with `status` before telling the user.
- **Sending account:** SMTP through Gmail with a separate app password for
  movies-cli, so either service's password can be revoked independently.
- **Recipient:** the Instinct inbox address lives in config only.
- **Instinct side:** after each request, schedule one fallback `status` check
  based on the reported ETA, at least 2 h out.

## Commands and API

CLI:

- `search "Il Gladiatore" [--type movie|tv] [--year 2000]`
- `request tmdb:movie:98 | tmdb:tv:1396 --seasons 1,2 [--language it|en]`
- `select icb:123 --for tmdb:movie:98`
- `jobs`, `status JOB`, `retry JOB`, `cancel JOB`
- `check`, `setup`, `worker`, `serve`

Every mutating command takes `--idempotency-key`.

API: `POST /v1/operations` and `GET /v1/help`, as in ebook-cli.

- The restricted token (Instinct) may call `search`, `request`, `select`,
  `jobs` and `status`.
- `retry` and `cancel` are owner-only.
- `status` reports progress, speed, ETA and free disk space.

## Reliability

- **Timeouts:** TMDB 10 s, qBittorrent 10 s, tracker 15 s, ffprobe 60 s.
- **Retries:** limited in number, exponential backoff with jitter, only on
  network errors, 5xx and 429. Never on 4xx authentication errors.
- **Tracker etiquette:** at most one request every 2 s, a few minutes of search
  caching, and at most one re-login every 10 minutes.
- **Health:** `/health/live` checks only the process. `/health/ready` fails when
  the database, qBittorrent, the library folder or the free-space reserve is
  broken.
- **Logs:** structured journald events with job ID, dependency, upstream status,
  retry count and failure class. Failures and state changes only, no routine
  info logs.
- **Resources:** systemd `MemoryMax` and `CPUQuota` on both units. Jellyfin's
  trickplay and chapter-image extraction are disabled, because decoding 4K on
  four Cortex-A55 cores would use up the CPU.
- **Rollout:** new units and a new category only. The single change to shared
  infrastructure is a new qBittorrent volume:
  - Back up `/opt/qbittorrent/compose.yaml` and its config first.
  - Recreate the container, then run `ebook check`.
  - Kill switch: stop `movies-worker`.
  - Revoke Instinct: set `api.client_token` to null.

## Cleanup (manual for now)

Because of hardlinks, disk space is freed only after **both** of these are
deleted:

- the torrent with its files in qBittorrent, after the 14 days of seeding
- the library folder under `/data/media`

A cleanup operation is a later iteration.

## Phases

**Phase 0: checks before writing code**
- [ ] User: create a TMDB account and an API Read Access Token.
- [ ] User: put the ICB credentials into the 0600 config, never into chat.
- [ ] User: create a Gmail app password for movies-cli.
- [ ] ICB: save real search, detail and download pages for tests. Read the
      rules on automated access and seeding. Set 100 torrents per page in the
      profile.
- [ ] ICB: find out where downloads come from (`download.php`, a magnet link, or
      a cache) and whether the torrents are flagged private.
- [ ] Playback test on the Streamer: 4K HEVC HDR10, Dolby Vision profile 8,
      Dolby Vision profile 7 remux, DTS-HD and TrueHD audio, PGS subtitles. The
      results define "confirmed playable".

**Phase 1: infrastructure**
- [ ] Create `/data/downloads/movies-cli` and `/data/media/{movies,tv}` (UID 1000).
- [ ] Add the qBittorrent volume and `movies-cli` category. Check queue limits so
      a large movie cannot hold up ebook downloads.
- [ ] Start Jellyfin, LAN only, with Italian metadata, trickplay and chapter
      images off, and the library mounted read-only.
- [ ] Install the Jellyfin app on the Streamer, connected over Ethernet if
      possible.
- [ ] Install ffmpeg on the host for ffprobe.

**Phase 2: v1 CLI for movies.** Config, setup and check; TMDB; the
`xbtit_html` adapter (ICB); the release-name parser and ranking, tested with real
Italian release names; the worker (download, verify, import, Jellyfin, outbox).

**Phase 3: TV series.** Season packs, episode mapping, requests for several
seasons, explicit partial results.

**Phase 4: agent API.** Apache vhost with Let's Encrypt, OpenAPI, `/v1/help`,
restricted token and quotas. Register the API in Instinct and set up its
fallback check.

**Phase 5: more trackers.** Girotorrent via `xbtit_html` if joined; the
`unit3d_api` adapter when a Share Island or ItaTorrents invite arrives.

**Later:** cleanup operation (Jellyfin played status plus seeding done);
following series that are still airing.
