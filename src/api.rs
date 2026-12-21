use crate::{
    config::Config,
    core::{self, Action},
    error::Error,
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Owner,
    Client,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Client => "client",
        }
    }
}
#[derive(Default)]
struct RateLimit {
    requests: VecDeque<Instant>,
}
impl RateLimit {
    fn check(&mut self, now: Instant, limit: u32) -> Option<u64> {
        while self.requests.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
            self.requests.pop_front();
        }
        if self.requests.len() >= limit as usize {
            return Some(60 - now.duration_since(*self.requests.front().unwrap()).as_secs());
        }
        self.requests.push_back(now);
        None
    }
}
#[derive(Clone)]
struct Api {
    config: Arc<Config>,
    slots: Arc<tokio::sync::Semaphore>,
    limits: Arc<Mutex<[RateLimit; 2]>>,
}
fn failure(status: StatusCode, error: Error) -> Response {
    (status, Json(json!({"ok":false,"error":error}))).into_response()
}
fn authorized(headers: &HeaderMap, c: &Config) -> Option<Role> {
    let provided = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer "))?;
    let digest = Sha256::digest(provided.as_bytes());
    if bool::from(digest.ct_eq(&Sha256::digest(c.api_token.as_bytes()))) {
        return Some(Role::Owner);
    }
    c.api
        .client_token
        .as_ref()
        .filter(|t| bool::from(digest.ct_eq(&Sha256::digest(t.as_bytes()))))
        .map(|_| Role::Client)
}
// Authentication and admission run before JSON parsing or upstream work.
async fn authenticate(State(api): State<Api>, mut request: Request, next: Next) -> Response {
    let Some(role) = authorized(request.headers(), &api.config) else {
        let mut r = failure(StatusCode::UNAUTHORIZED, Error::new("unauthorized", "Bearer token required", 5));
        r.headers_mut().insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        return r;
    };
    let wait = match api.limits.lock() {
        Ok(mut l) => l[if role == Role::Owner { 0 } else { 1 }].check(Instant::now(), api.config.api.requests_per_minute),
        Err(_) => return failure(StatusCode::INTERNAL_SERVER_ERROR, Error::internal("API rate limiter unavailable")),
    };
    if let Some(wait) = wait {
        let mut r = failure(
            StatusCode::TOO_MANY_REQUESTS,
            Error::new("rate_limited", "API request limit reached; wait for Retry-After before retrying", 4).retryable(),
        );
        r.headers_mut().insert(header::RETRY_AFTER, wait.to_string().parse().unwrap());
        return r;
    }
    request.extensions_mut().insert(role);
    next.run(request).await
}
async fn deadline(request: Request, next: Next) -> Response {
    match tokio::time::timeout(Duration::from_secs(120), next.run(request)).await {
        Ok(r) => r,
        Err(_) => failure(
            StatusCode::REQUEST_TIMEOUT,
            Error::new("request_timeout", "Request exceeded its deadline; retry with the same idempotency key", 4).retryable(),
        ),
    }
}

fn help_document(c: &Config, role: Role) -> Value {
    json!({
        "api_version": env!("CARGO_PKG_VERSION"),
        "purpose": "Find movies and TV series (mostly Italian audio), download the best release (2160p preferred, never below 1080p) through qBittorrent, and add it to the home Jellyfin library for the Google TV Streamer.",
        "authentication": {"scheme":"Bearer", "credential_role":role.name(),
            "allowed_actions":["search","releases","request","select","jobs","status","retry","cancel"]},
        "operations": {
            "search": "Read-only TMDB lookup. Returns titles with title_id (tmdb:movie:N or tmdb:tv:N) and suggested_title_id when unambiguous. Creates nothing.",
            "releases": "Read-only Share Island lookup for a title_id. Returns ranked releases with freeleech_percent, eligible/automatic flags and reasons. The full torrent downloads even for a subset of seasons. Creates nothing.",
            "request": "Main action. Give query (+ optional kind movie|tv, year) or title_id, optional seasons (TV, default all), optional language (it default, or en), and idempotency_key. Picks the best release automatically and creates jobs. May instead return status clarification_required (ambiguous_title: pick a title_id; or no confident release: pick a release_id and call select), no_eligible_release, not_found, or existing (already downloading/downloaded; nothing new created).",
            "select": "Download one eligible release_id from releases/request candidates, with its title_id, optional seasons and an idempotency_key. Add force=true only when the user explicitly insists on that exact release despite its reasons (for example they verified Italian audio themselves): quality filters are skipped but the Share Island category and known TMDB ID must match and the worker reports quality/language problems as warnings instead of rejecting.",
            "jobs": "List jobs.",
            "status": "Read one job by job_id: state, progress, eta_seconds, result (warnings, missing_episodes, notification).",
            "retry": "Resume a failed, stalled or needs_attention job.",
            "cancel": "Cancel before qBittorrent submission only. Private torrents must finish downloading and seeding."
        },
        "workflow": [
            "When the user asks to watch something, call request with their words as query (and kind/year if they said it). Use a new idempotency_key per user request; reuse it only to repeat the same call after a timeout.",
            "If status is clarification_required with reason ambiguous_title, ask the user which candidate they mean (title, year, kind), then call request with that title_id.",
            "If status is clarification_required for releases, present the candidates (resolution, source, size) and call select with the chosen release_id.",
            "If status is no_eligible_release, explain the reasons (for example only 720p, or no Italian audio). Offer language en only if the user wants English.",
            "If the user names a specific release they want anyway and select fails with release_not_eligible, repeat select with force=true and the same title_id/seasons but a new idempotency_key; tell the user which reasons were overridden.",
            "After status queued, tell the user it started, then schedule a status check about eta_seconds later (at least 2 hours out if unknown). An email to Instinct will also announce ready/failed/stalled/rejected/needs_attention; always confirm with status before telling the user.",
            "When state is ready, tell the user it is in Jellyfin (Film or Serie TV). Mention result.missing_episodes or warnings if present."
        ],
        "states": {
            "in_progress": ["queued","adding","downloading","verifying","importing","publishing"],
            "ready": "Visible in Jellyfin; can be watched now.",
            "stalled": "No download progress for a long time. Offer retry (keep waiting) or another release via releases + select.",
            "rejected": "Downloaded files failed checks (e.g. no Italian audio, resolution too low). Offer another release via releases + select.",
            "needs_attention": "Files could not be fully placed or indexed. Report error.code; the owner may need to look.",
            "failed": "Report error.code and error.message; retry once if retryable is true.",
            "cancelled": "Stopped on request."
        },
        "limits": {"requests_per_minute": c.api.requests_per_minute, "new_jobs_per_rolling_24_hours": c.api.jobs_per_day,
            "max_active_jobs": c.policy.max_active_jobs, "max_movie_bytes": c.policy.max_movie_bytes,
            "max_season_bytes": c.policy.max_season_bytes, "min_resolution": c.policy.min_resolution, "max_request_bytes": 8192},
        "http": {"method":"POST", "path":"/v1/operations", "content_type":"application/json", "client_timeout_seconds":130},
        "examples": {
            "request": {"action":"request","query":"Il gladiatore","kind":"movie","idempotency_key":"REPLACE_WITH_UNIQUE_KEY"},
            "request_tv": {"action":"request","query":"Breaking Bad","kind":"tv","seasons":[1,2],"idempotency_key":"REPLACE_WITH_UNIQUE_KEY"},
            "select": {"action":"select","release_id":"shareisland:123","title_id":"tmdb:movie:98","idempotency_key":"REPLACE_WITH_UNIQUE_KEY"},
            "select_forced": {"action":"select","release_id":"shareisland:123","title_id":"tmdb:tv:87108","seasons":[1],"force":true,"idempotency_key":"REPLACE_WITH_UNIQUE_KEY"},
            "status": {"action":"status","job_id":"REPLACE_WITH_JOB_ID"}
        },
        "errors": {
            "reporting": "Report the HTTP status and error.code/message. Never invent progress or readiness.",
            "rate_limited": "Wait Retry-After seconds, then repeat the same body.",
            "busy": "Wait 15 seconds, then repeat the same body.",
            "daily_quota_exceeded": "New downloads are limited per 24 hours; status still works.",
            "dependency_unavailable": "A tracker, TMDB or the home server is unreachable; retry later."
        }
    })
}
async fn help(State(api): State<Api>, Extension(role): Extension<Role>) -> Json<Value> {
    Json(json!({"ok":true,"data":help_document(&api.config, role)}))
}
async fn ready(State(api): State<Api>) -> Response {
    let c = api.config.clone();
    match tokio::task::spawn_blocking(move || crate::readiness(&c)).await {
        Ok((true, v)) => (StatusCode::OK, Json(v)).into_response(),
        Ok((false, v)) => (StatusCode::SERVICE_UNAVAILABLE, Json(v)).into_response(),
        Err(_) => failure(StatusCode::SERVICE_UNAVAILABLE, Error::internal("readiness check crashed")),
    }
}
async fn operation(
    State(api): State<Api>,
    Extension(role): Extension<Role>,
    payload: std::result::Result<Json<Action>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(action)) = payload else {
        return failure(StatusCode::BAD_REQUEST, Error::invalid("Invalid operation JSON or request too large; see GET /v1/help"));
    };
    let name = action.name();
    let Ok(permit) = api.slots.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS, Error::new("busy", "Too many concurrent operations", 4).retryable());
    };
    let limit = (role == Role::Client).then_some(api.config.api.jobs_per_day);
    match tokio::task::spawn_blocking(move || {
        let _permit = permit; // Hold admission even if the caller disconnects.
        let started = Instant::now();
        let result = core::execute(&api.config, action, limit);
        let ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(v) if matches!(name, "request" | "select" | "retry" | "cancel") => eprintln!(
                "{}",
                json!({"event":"api_operation","client":role.name(),"action":name,"ok":true,"status":v["status"],"ms":ms})
            ),
            Err(e) => eprintln!("{}", json!({"event":"api_operation","client":role.name(),"action":name,"ok":false,"error_code":e.code,"ms":ms})),
            _ => {}
        }
        result
    })
    .await
    {
        Ok(Ok(v)) => Json(json!({"ok":true,"data":v})).into_response(),
        Ok(Err(e)) => {
            let status = if e.code == "daily_quota_exceeded" {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                match e.exit {
                    2 => StatusCode::BAD_REQUEST,
                    3 => StatusCode::NOT_FOUND,
                    4 => StatusCode::BAD_GATEWAY,
                    5 => StatusCode::CONFLICT,
                    6 => StatusCode::UNPROCESSABLE_ENTITY,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                }
            };
            failure(status, e)
        }
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, Error::internal("Operation terminated unexpectedly")),
    }
}
pub fn serve(c: Config, listen: std::net::SocketAddr) -> crate::error::Result<()> {
    if !listen.ip().is_loopback() {
        return Err(Error::invalid("API must bind to loopback; publish it through the HTTPS reverse proxy"));
    }
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let api = Api {
            config: Arc::new(c),
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
            limits: Arc::new(Mutex::new([RateLimit::default(), RateLimit::default()])),
        };
        let app = Router::new()
            .route("/v1/operations", post(operation))
            .route("/v1/help", get(help))
            .route_layer(axum::middleware::from_fn_with_state(api.clone(), authenticate))
            .route("/health/live", get(|| async { Json(json!({"live":true})) }))
            .route("/health/ready", get(ready))
            .layer(DefaultBodyLimit::max(8192))
            .layer(axum::middleware::from_fn(deadline))
            .with_state(api);
        let listener = tokio::net::TcpListener::bind(listen).await?;
        eprintln!("{}", json!({"event":"api_started","listen":listen}));
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                if let Err(e) = tokio::signal::ctrl_c().await {
                    eprintln!("{}", json!({"event":"signal_handler_failed","error":e.to_string()}));
                }
            })
            .await
            .map_err(Into::into)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sliding_rate_limit_and_distinct_credentials() {
        let mut l = RateLimit::default();
        let t = Instant::now();
        assert_eq!(l.check(t, 2), None);
        assert_eq!(l.check(t + Duration::from_secs(59), 2), None);
        assert_eq!(l.check(t + Duration::from_secs(59), 2), Some(1));
        assert_eq!(l.check(t + Duration::from_secs(60), 2), None);
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::config::test_config(d.path());
        c.api.client_token = Some("client-secret-for-testing-only-123456".into());
        let mut h = HeaderMap::new();
        assert!(authorized(&h, &c).is_none());
        h.insert(header::AUTHORIZATION, format!("Bearer {}", c.api_token).parse().unwrap());
        assert!(authorized(&h, &c) == Some(Role::Owner));
        h.insert(header::AUTHORIZATION, "Bearer client-secret-for-testing-only-123456".parse().unwrap());
        assert!(authorized(&h, &c) == Some(Role::Client));
        c.api.client_token = None;
        assert!(authorized(&h, &c).is_none());
    }
}
