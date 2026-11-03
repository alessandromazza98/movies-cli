use crate::error::{Error, Result};
use reqwest::blocking::{Client, ClientBuilder, Response};
use std::{io::Read, time::Duration};

pub const USER_AGENT: &str = concat!("movies-cli/", env!("CARGO_PKG_VERSION"));

/// Base client: bounded connect/total timeouts and no redirects unless a
/// caller opts in. Every remote call in this program goes through one.
pub fn builder(timeout_secs: u64) -> ClientBuilder {
    Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT)
}
pub fn client(timeout_secs: u64) -> Result<Client> {
    builder(timeout_secs)
        .build()
        .map_err(|_| Error::internal("HTTP client initialization failed"))
}

/// Classify the HTTP status and read at most `limit` bytes of the body.
/// 429 and 5xx are retryable; other non-2xx statuses are not.
pub fn body(r: Response, limit: u64, op: &str) -> Result<Vec<u8>> {
    let status = r.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(Error::new(
            "dependency_unavailable",
            format!("{op} returned HTTP {}", status.as_u16()),
            4,
        )
        .retryable());
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(Error::new(
            "dependency_auth_failed",
            format!("{op} rejected the configured credentials (HTTP {})", status.as_u16()),
            4,
        ));
    }
    if !status.is_success() {
        return Err(Error::upstream(format!(
            "{op} returned HTTP {}",
            status.as_u16()
        )));
    }
    let mut b = Vec::new();
    r.take(limit + 1)
        .read_to_end(&mut b)
        .map_err(|_| Error::dependency(op))?;
    if b.len() as u64 > limit {
        return Err(Error::upstream(format!("{op}: response exceeds {limit} bytes")));
    }
    Ok(b)
}
pub fn send(req: reqwest::blocking::RequestBuilder, op: &str) -> Result<Response> {
    req.send().map_err(|e| {
        let mut err = Error::dependency(op);
        if e.is_timeout() {
            err.message = format!("{op} timed out");
            err.code = "dependency_timeout".into();
        }
        err
    })
}

/// Bounded retry for idempotent calls: at most `attempts` tries, exponential
/// backoff from 500 ms with full jitter. Only retryable errors are retried.
pub fn retry<T>(attempts: u32, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut n = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if e.retryable && n + 1 < attempts => {
                let cap = 500u64 << n;
                std::thread::sleep(Duration::from_millis(cap / 2 + fastrand::u64(0..=cap / 2)));
                n += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_stops_on_permanent_errors_and_bounds_attempts() {
        let mut calls = 0;
        let r: Result<()> = retry(3, || {
            calls += 1;
            Err(Error::invalid("no"))
        });
        assert!(r.is_err());
        assert_eq!(calls, 1);
        let mut calls = 0;
        let r: Result<()> = retry(3, || {
            calls += 1;
            Err(Error::dependency("x"))
        });
        assert!(r.is_err());
        assert_eq!(calls, 3);
    }
}
